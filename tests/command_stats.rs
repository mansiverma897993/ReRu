#![forbid(unsafe_code)]
// SPDX-License-Identifier: AGPL-3.0-only
#[path = "common/client.rs"]
#[allow(dead_code)]
mod client;
#[allow(dead_code)]
mod common;

use client::{array, integer, ok, queued, Client, Reply};
use common::Server;
use std::collections::BTreeMap;

/// `(calls, rejected_calls, failed_calls)`; timings vary, so tests check them separately.
type Counts = (u64, u64, u64);

fn info(client: &mut Client, sections: &[&[u8]]) -> String {
    let mut command = vec![b"INFO".as_slice()];
    command.extend_from_slice(sections);
    match client.call(&command) {
        Reply::Bulk(Some(report)) => String::from_utf8(report).unwrap(),
        other => panic!("expected an INFO report, got {other:?}"),
    }
}

/// Parse every row strictly, so a malformed field fails the test.
fn rows(report: &str) -> Vec<(String, BTreeMap<String, String>)> {
    report
        .lines()
        .filter_map(|line| line.strip_prefix("cmdstat_"))
        .map(|line| {
            let (name, fields) = line.split_once(':').unwrap();
            let fields: Vec<_> = fields
                .split(',')
                .map(|field| field.split_once('=').unwrap())
                .collect();
            let names: Vec<_> = fields.iter().map(|(name, _)| *name).collect();
            assert_eq!(
                names,
                [
                    "calls",
                    "usec",
                    "usec_per_call",
                    "rejected_calls",
                    "failed_calls"
                ]
            );
            let fields = fields
                .into_iter()
                .map(|(name, value)| (name.to_owned(), value.to_owned()))
                .collect();
            (name.to_owned(), fields)
        })
        .collect()
}

/// Counters without the bookkeeping commands the tests issue themselves.
fn counts(client: &mut Client) -> BTreeMap<String, Counts> {
    rows(&info(client, &[b"commandstats"]))
        .into_iter()
        .filter(|(name, _)| name != "info" && name != "config|resetstat")
        .map(|(name, fields)| {
            let number = |field: &str| fields[field].parse().unwrap();
            let counts = (
                number("calls"),
                number("rejected_calls"),
                number("failed_calls"),
            );
            (name, counts)
        })
        .collect()
}

fn expected(rows: &[(&str, Counts)]) -> BTreeMap<String, Counts> {
    rows.iter()
        .map(|(name, counts)| ((*name).to_owned(), *counts))
        .collect()
}

fn reset(client: &mut Client) {
    assert_eq!(client.call(&[b"CONFIG", b"RESETSTAT"]), ok());
}

fn error_starts_with(reply: Reply, prefix: &[u8]) {
    assert!(
        matches!(&reply, Reply::Error(message) if message.starts_with(prefix)),
        "{reply:?}"
    );
}

/// The bounds that `LATENCY HISTOGRAM` uses in Redis 8.10.2, in microseconds.
const BOUNDS: [i64; 21] = [
    1, 2, 4, 8, 16, 33, 66, 132, 264, 528, 1056, 2113, 4227, 8454, 16908, 33816, 67633, 135266,
    270532, 541065, 1073741,
];

fn histogram(client: &mut Client, names: &[&[u8]]) -> Vec<String> {
    let mut command = vec![b"LATENCY".as_slice(), b"HISTOGRAM"];
    command.extend_from_slice(names);
    histogram_calls(&client.call(&command))
}

/// `name=calls` for each entry of a `LATENCY HISTOGRAM` reply. The times differ
/// on every run, so check only what always holds: known bounds in rising order,
/// and counts that rise with them and end at `calls`.
fn histogram_calls(reply: &Reply) -> Vec<String> {
    let Reply::Array(Some(entries)) = reply else {
        panic!("expected histograms, got {reply:?}");
    };
    entries
        .chunks(2)
        .map(|entry| {
            let [Reply::Bulk(Some(name)), Reply::Array(Some(fields))] = entry else {
                panic!("expected a name and its fields, got {entry:?}");
            };
            let [first, Reply::Integer(calls), second, Reply::Array(Some(counts))] =
                fields.as_slice()
            else {
                panic!("expected calls and a histogram, got {fields:?}");
            };
            assert_eq!(first, &Reply::Bulk(Some(b"calls".to_vec())));
            assert_eq!(second, &Reply::Bulk(Some(b"histogram_usec".to_vec())));
            let mut last = (0, 0);
            for pair in counts.chunks(2) {
                let [Reply::Integer(bound), Reply::Integer(count)] = pair else {
                    panic!("expected a bound and a count, got {pair:?}");
                };
                assert!(BOUNDS.contains(bound), "{entry:?}");
                assert!(*bound > last.0 && *count > last.1, "{entry:?}");
                last = (*bound, *count);
            }
            assert_eq!(last.1, *calls, "{entry:?}");
            format!("{}={calls}", String::from_utf8_lossy(name))
        })
        .collect()
}

/// The commands in `INFO latencystats`, with every line checked.
fn percentile_rows(report: &str) -> Vec<String> {
    report
        .lines()
        .filter_map(|line| line.strip_prefix("latency_percentiles_usec_"))
        .map(|line| {
            let (name, fields) = line.split_once(':').unwrap();
            let fields: Vec<_> = fields
                .split(',')
                .map(|field| field.split_once('=').unwrap())
                .collect();
            let names: Vec<_> = fields.iter().map(|(name, _)| *name).collect();
            assert_eq!(names, ["p50", "p99", "p99.9"]);
            let values: Vec<f64> = fields
                .iter()
                .map(|(_, value)| {
                    assert_eq!(value.split_once('.').unwrap().1.len(), 3, "{line}");
                    value.parse().unwrap()
                })
                .collect();
            assert!(values[0] > 0.0 && values.is_sorted(), "{line}");
            name.to_owned()
        })
        .collect()
}

#[test]
fn successful_calls_are_counted_per_lowercase_command_name() {
    let server = Server::start();
    let mut client = Client::new(&server);
    assert_eq!(info(&mut client, &[b"commandstats"]), "# Commandstats\r\n");
    reset(&mut client);

    assert_eq!(client.call(&[b"SET", b"k", b"v"]), ok());
    client.call(&[b"GET", b"k"]);
    client.call(&[b"gEt", b"missing"]);
    client.call(&[b"CLIENT", b"ID"]);
    assert_eq!(
        counts(&mut client),
        expected(&[
            ("client|id", (1, 0, 0)),
            ("get", (2, 0, 0)),
            ("set", (1, 0, 0)),
        ])
    );
}

#[test]
fn rejected_and_failed_calls_are_counted_separately() {
    let server = Server::start();
    let mut client = Client::new(&server);
    client.call(&[b"SET", b"k", b"v"]);
    reset(&mut client);

    // Declared arity is checked before execution, so these are not calls.
    error_starts_with(client.call(&[b"GET"]), b"ERR wrong number");
    error_starts_with(client.call(&[b"CONFIG", b"GET"]), b"ERR wrong number");
    error_starts_with(client.call(&[b"CONFIG"]), b"ERR wrong number");
    // ReRu words some arity errors differently; they are still refusals.
    error_starts_with(client.call(&[b"XREAD"]), b"ERR");
    error_starts_with(client.call(&[b"XTRIM", b"k"]), b"ERR");
    error_starts_with(client.call(&[b"PUBSUB", b"NUMPAT", b"x"]), b"ERR");
    // These satisfy the declared arity and fail while running.
    error_starts_with(client.call(&[b"LPUSH", b"k", b"x"]), b"WRONGTYPE");
    error_starts_with(
        client.call(&[b"MSET", b"a", b"1", b"b"]),
        b"ERR wrong number",
    );
    // Redis keeps no row for a name it cannot resolve.
    error_starts_with(client.call(&[b"NOPE"]), b"ERR unknown command");
    client.call(&[b"CLIENT", b"BOGUS"]);

    assert_eq!(
        counts(&mut client),
        expected(&[
            ("config", (0, 1, 0)),
            ("config|get", (0, 1, 0)),
            ("get", (0, 1, 0)),
            ("lpush", (1, 0, 1)),
            ("mset", (1, 0, 1)),
            ("pubsub|numpat", (0, 1, 0)),
            ("xread", (0, 1, 0)),
            ("xtrim", (0, 1, 0)),
        ])
    );
}

#[test]
fn transactions_count_queued_commands_when_they_execute() {
    let server = Server::start();
    let mut client = Client::new(&server);
    client.call(&[b"SET", b"k", b"v"]);
    reset(&mut client);

    assert_eq!(client.call(&[b"MULTI"]), ok());
    assert_eq!(client.call(&[b"GET", b"k"]), queued());
    error_starts_with(client.call(&[b"GET"]), b"ERR wrong number");
    error_starts_with(client.call(&[b"EXEC"]), b"EXECABORT");
    // The queued GET never ran.
    assert_eq!(
        counts(&mut client),
        expected(&[
            ("exec", (1, 0, 1)),
            ("get", (0, 1, 0)),
            ("multi", (1, 0, 0)),
        ])
    );
    reset(&mut client);

    assert_eq!(client.call(&[b"MULTI"]), ok());
    error_starts_with(client.call(&[b"MULTI"]), b"ERR MULTI");
    error_starts_with(client.call(&[b"WATCH", b"k"]), b"ERR WATCH");
    assert_eq!(client.call(&[b"GET", b"k"]), queued());
    assert_eq!(client.call(&[b"LPUSH", b"k", b"x"]), queued());
    assert!(matches!(client.call(&[b"EXEC"]), Reply::Array(Some(_))));
    error_starts_with(client.call(&[b"EXEC"]), b"ERR EXEC without MULTI");
    assert_eq!(
        counts(&mut client),
        expected(&[
            ("exec", (2, 0, 1)),
            ("get", (1, 0, 0)),
            ("lpush", (1, 0, 1)),
            ("multi", (2, 0, 1)),
            ("watch", (1, 0, 1)),
        ])
    );
}

#[test]
fn unauthenticated_and_out_of_memory_commands_are_rejected() {
    let server = Server::start_with(&["--requirepass", "secret", "--maxmemory", "200"]);
    let mut client = Client::new(&server);
    error_starts_with(client.call(&[b"GET", b"k"]), b"NOAUTH");
    assert_eq!(client.call(&[b"AUTH", b"secret"]), ok());
    error_starts_with(client.call(&[b"SET", b"k", &[b'x'; 500]]), b"OOM");
    assert_eq!(
        counts(&mut client),
        expected(&[("auth", (1, 0, 0)), ("get", (0, 1, 0)), ("set", (0, 1, 0)),])
    );
}

#[test]
fn subscribed_connections_count_pubsub_commands_and_context_rejections() {
    let server = Server::start();
    let mut subscriber = Client::new(&server);
    let mut observer = Client::new(&server);
    subscriber.call(&[b"SUBSCRIBE", b"news"]);
    subscriber.call(&[b"PING"]);
    error_starts_with(subscriber.call(&[b"GET", b"k"]), b"ERR Can't execute");
    assert_eq!(
        subscriber.call(&[b"RESET"]),
        Reply::Simple(b"RESET".to_vec())
    );
    error_starts_with(subscriber.call(&[b"SUBSCRIBE"]), b"ERR wrong number");
    error_starts_with(subscriber.call(&[b"RESET", b"x"]), b"ERR wrong number");
    assert_eq!(subscriber.call(&[b"QUIT"]), ok());
    assert_eq!(
        counts(&mut observer),
        expected(&[
            ("get", (0, 1, 0)),
            ("ping", (1, 0, 0)),
            ("quit", (1, 0, 0)),
            ("reset", (1, 1, 0)),
            ("subscribe", (1, 1, 0)),
        ])
    );
}

#[test]
fn blocked_time_is_not_reported_as_execution_time() {
    let server = Server::start();
    let mut client = Client::new(&server);
    assert_eq!(
        client.call(&[b"BLPOP", b"empty", b"0.05"]),
        Reply::Array(None)
    );
    let report = info(&mut client, &[b"commandstats"]);
    assert!(
        report.contains(
            "cmdstat_blpop:calls=1,usec=0,usec_per_call=0.00,rejected_calls=0,failed_calls=0\r\n"
        ),
        "{report}"
    );
}

#[test]
fn resetstat_clears_the_section_then_counts_itself() {
    let server = Server::start();
    let mut client = Client::new(&server);
    client.call(&[b"SET", b"k", b"v"]);
    client.call(&[b"GET"]);
    reset(&mut client);
    let names: Vec<_> = rows(&info(&mut client, &[b"commandstats"]))
        .into_iter()
        .map(|(name, _)| name)
        .collect();
    assert_eq!(names, ["config|resetstat"]);
}

#[test]
fn rows_are_sorted_and_the_section_is_opt_in() {
    let server = Server::start();
    let mut client = Client::new(&server);
    for index in 0..200u32 {
        let key = index.to_string();
        assert_eq!(client.call(&[b"SADD", b"s", key.as_bytes()]), integer(1));
    }
    client.call(&[b"GET", b"k"]);
    for sections in [vec![], vec![b"default".as_slice()], vec![b"stats"]] {
        assert!(!info(&mut client, &sections).contains("Commandstats"));
    }
    for sections in [
        vec![b"COMMANDSTATS".as_slice()],
        vec![b"all"],
        vec![b"everything"],
        vec![b"commandstats", b"keyspace"],
    ] {
        let report = info(&mut client, &sections);
        assert_eq!(report.matches("# Commandstats\r\n").count(), 1);
        let rows = rows(&report);
        let names: Vec<_> = rows.iter().map(|(name, _)| name.clone()).collect();
        let mut sorted = names.clone();
        sorted.sort();
        assert_eq!(names, sorted);

        let (_, sadd) = rows.iter().find(|(name, _)| name == "sadd").unwrap();
        let usec: u64 = sadd["usec"].parse().unwrap();
        assert!(usec > 0, "200 writes cannot take less than a microsecond");
        assert_eq!(sadd["usec_per_call"], format!("{:.2}", usec as f64 / 200.0));
        if let Some((before, _)) = report.split_once("# Keyspace") {
            assert!(before.ends_with("\r\n\r\n"));
        }
    }
}

#[test]
fn error_replies_are_counted_by_prefix() {
    let server = Server::start();
    let mut client = Client::new(&server);
    client.call(&[b"SET", b"k", b"v"]);
    reset(&mut client);
    assert_eq!(info(&mut client, &[b"errorstats"]), "# Errorstats\r\n");

    error_starts_with(client.call(&[b"NOPE"]), b"ERR");
    error_starts_with(client.call(&[b"GET"]), b"ERR");
    error_starts_with(client.call(&[b"LPUSH", b"k", b"x"]), b"WRONGTYPE");
    // Errors nested in an EXEC reply count once each.
    assert_eq!(client.call(&[b"MULTI"]), ok());
    assert_eq!(client.call(&[b"LPUSH", b"k", b"x"]), queued());
    assert_eq!(client.call(&[b"INCR", b"k"]), queued());
    assert!(matches!(client.call(&[b"EXEC"]), Reply::Array(Some(_))));
    // A command refused at queue time counts once, and so does the abort.
    assert_eq!(client.call(&[b"MULTI"]), ok());
    error_starts_with(client.call(&[b"GET"]), b"ERR");
    error_starts_with(client.call(&[b"EXEC"]), b"EXECABORT");
    // These replies are not written by the usual dispatch path.
    error_starts_with(client.call(&[b"RESET", b"x"]), b"ERR");
    error_starts_with(client.call(&[b"SUBSCRIBE"]), b"ERR");
    let mut subscriber = Client::new(&server);
    subscriber.call(&[b"SUBSCRIBE", b"c"]);
    error_starts_with(subscriber.call(&[b"GET", b"k"]), b"ERR");
    error_starts_with(subscriber.call(&[b"EXEC"]), b"EXECABORT");
    error_starts_with(subscriber.call(&[b"PING", b"a", b"b"]), b"ERR");
    // An error counts even when the client asked for no reply.
    client.send(&[b"CLIENT", b"REPLY", b"SKIP"]);
    client.send(&[b"NOPE"]);
    assert_eq!(client.call(&[b"PING"]), Reply::Simple("PONG".into()));

    assert_eq!(
        info(&mut client, &[b"errorstats"]),
        "# Errorstats\r\nerrorstat_ERR:count=9\r\nerrorstat_EXECABORT:count=2\r\n\
         errorstat_WRONGTYPE:count=2\r\n"
    );
    reset(&mut client);
    assert_eq!(info(&mut client, &[b"errorstats"]), "# Errorstats\r\n");
}

#[test]
fn errors_before_authentication_are_counted() {
    let server = Server::start_with(&["--requirepass", "secret"]);
    let mut client = Client::new(&server);
    error_starts_with(client.call(&[b"GET", b"k"]), b"NOAUTH");
    error_starts_with(client.call(&[b"MULTI"]), b"NOAUTH");
    error_starts_with(client.call(&[b"AUTH", b"wrong"]), b"WRONGPASS");
    assert_eq!(client.call(&[b"AUTH", b"secret"]), ok());
    assert_eq!(
        info(&mut client, &[b"errorstats"]),
        "# Errorstats\r\nerrorstat_NOAUTH:count=2\r\nerrorstat_WRONGPASS:count=1\r\n"
    );
}

#[test]
fn errorstats_is_in_the_default_report() {
    let server = Server::start();
    let mut client = Client::new(&server);
    error_starts_with(client.call(&[b"NOPE"]), b"ERR");
    for sections in [
        vec![],
        vec![b"default".as_slice()],
        vec![b"all"],
        vec![b"everything"],
        vec![b"ERRORSTATS"],
        vec![b"errorstats", b"keyspace"],
    ] {
        let report = info(&mut client, &sections);
        assert!(
            report.contains("# Errorstats\r\nerrorstat_ERR:count=1\r\n"),
            "{sections:?}"
        );
        if let Some((before, _)) = report.split_once("# Keyspace") {
            assert!(before.ends_with("\r\n\r\n"), "{sections:?}");
        }
    }
    for sections in [vec![b"stats".as_slice()], vec![b"commandstats"]] {
        assert!(!info(&mut client, &sections).contains("Errorstats"));
    }
}

#[test]
fn writes_refused_by_a_replica_are_rejected() {
    let primary = Server::start();
    let port = primary.port.to_string();
    let replica = Server::start_with(&["--replicaof", "127.0.0.1", &port]);
    let mut client = Client::new(&replica);
    error_starts_with(client.call(&[b"SET", b"k", b"v"]), b"READONLY");
    client.call(&[b"GET", b"k"]);
    assert_eq!(
        counts(&mut client),
        expected(&[("get", (1, 0, 0)), ("set", (0, 1, 0))])
    );
}

#[test]
fn counters_match_redis_reference() {
    let Ok(port) = std::env::var("RERU_REDIS_REFERENCE_PORT") else {
        return;
    };
    let server = Server::start();
    let mut ours = Client::new(&server);
    let mut redis = Client::on_port(port.parse().unwrap());
    let key = b"reru-diff:commandstats".as_slice();
    let commands: &[&[&[u8]]] = &[
        &[b"DEL", key],
        &[b"CONFIG", b"RESETSTAT"],
        &[b"SET", key, b"v"],
        &[b"GET", key],
        &[b"GET"],
        &[b"GET", key, b"extra"],
        &[b"SET", key, b"v", b"BOGUS"],
        &[b"MSET", key, b"1", b"odd"],
        &[b"LPUSH", key, b"x"],
        &[b"NOPE"],
        &[b"CLIENT"],
        &[b"CLIENT", b"BOGUS"],
        &[b"CLIENT", b"ID"],
        &[b"CONFIG", b"GET"],
        &[b"OBJECT"],
        &[b"PUBSUB"],
        &[b"PUBSUB", b"NUMPAT"],
        &[b"PUBSUB", b"NUMPAT", b"extra"],
        &[b"PUBSUB", b"CHANNELS", b"a", b"b"],
        &[b"SLOWLOG", b"GET", b"1", b"2"],
        &[b"SLOWLOG", b"LEN", b"extra"],
        &[b"XREAD"],
        &[b"XTRIM", key],
        &[b"ACL"],
        &[b"ACL", b"WHOAMI", b"extra"],
        &[b"MULTI"],
        &[b"MULTI"],
        &[b"WATCH", key],
        &[b"GET", key],
        &[b"LPUSH", key, b"x"],
        &[b"EXEC"],
        &[b"EXEC"],
        &[b"MULTI"],
        &[b"GET"],
        &[b"SET", key, b"never"],
        &[b"EXEC"],
        &[b"DISCARD"],
        &[b"MULTI"],
        &[b"EXEC", b"extra"],
        &[b"BLPOP", b"reru-diff:commandstats:none", b"0.01"],
        &[b"SUBSCRIBE", b"reru-diff:commandstats"],
        &[b"GET", key],
        &[b"PING"],
        &[b"RESET", b"extra"],
        &[b"RESET"],
        &[b"DEL", key],
    ];
    for command in commands {
        ours.call(command);
        redis.call(command);
    }
    assert_eq!(counts(&mut ours), counts(&mut redis));
    assert_eq!(
        info(&mut ours, &[b"errorstats"]),
        info(&mut redis, &[b"errorstats"])
    );

    for names in [
        &[b"set".as_slice(), b"GET", b"nope", b"", b"hget", b"get"][..],
        &[b"lpush", b"mset", b"multi", b"watch", b"exec", b"discard"],
        &[
            b"client",
            b"CLIENT|ID",
            b"client|",
            b"client|id|x",
            b"Pubsub",
        ],
        &[b"config", b"config|get", b"acl", b"get|"],
        &[b"nope"],
    ] {
        // Redis lists the subcommands of a command in hash order, and that is a
        // new one every time it starts.
        let sorted = |mut rows: Vec<String>| {
            rows.sort();
            rows
        };
        let found = sorted(histogram(&mut ours, names));
        assert_eq!(found, sorted(histogram(&mut redis, names)), "{names:?}");
    }
    // Redis lists all commands in hash order, and only Redis times BLPOP
    // outside MULTI.
    let comparable = |mut rows: Vec<String>| {
        rows.retain(|row| !row.starts_with("blpop"));
        rows.sort();
        rows
    };
    assert_eq!(
        histogram(&mut ours, &[]),
        comparable(histogram(&mut redis, &[]))
    );
    assert_eq!(
        percentile_rows(&info(&mut ours, &[b"latencystats"])),
        comparable(percentile_rows(&info(&mut redis, &[b"latencystats"])))
    );
}

#[test]
fn exec_time_includes_the_commands_it_runs() {
    let server = Server::start();
    let mut client = Client::new(&server);
    assert_eq!(client.call(&[b"MULTI"]), ok());
    for index in 0..200u32 {
        let member = index.to_string();
        assert_eq!(client.call(&[b"SADD", b"s", member.as_bytes()]), queued());
    }
    client.call(&[b"EXEC"]);
    let rows: BTreeMap<_, _> = rows(&info(&mut client, &[b"commandstats"]))
        .into_iter()
        .collect();
    let usec = |name: &str| rows[name]["usec"].parse::<u64>().unwrap();
    assert!(usec("sadd") > 0);
    assert!(usec("exec") >= usec("sadd"));
}

#[test]
fn histogram_lists_commands_that_ran_by_name() {
    let server = Server::start();
    let mut client = Client::new(&server);
    assert_eq!(client.call(&[b"LATENCY", b"HISTOGRAM"]), array(vec![]));

    client.call(&[b"SET", b"k", b"v"]);
    client.call(&[b"GET", b"k"]);
    client.call(&[b"gEt", b"missing"]);
    // A failed call ran, so it counts. A refused one did not.
    error_starts_with(client.call(&[b"LPUSH", b"k", b"x"]), b"WRONGTYPE");
    error_starts_with(client.call(&[b"GET"]), b"ERR wrong number");
    error_starts_with(client.call(&[b"INCR"]), b"ERR wrong number");
    assert_eq!(
        histogram(&mut client, &[]),
        ["get=2", "latency|histogram=1", "lpush=1", "set=1"]
    );
}

#[test]
fn histogram_takes_names_in_any_case_and_keeps_their_order() {
    let server = Server::start();
    let mut client = Client::new(&server);
    client.call(&[b"SET", b"k", b"v"]);
    client.call(&[b"GET", b"k"]);
    // Unknown names and commands without calls are left out.
    assert_eq!(
        histogram(
            &mut client,
            &[b"SET", b"nope", b"get", b"", b"incr", b"\xff", b"Get"]
        ),
        ["set=1", "get=1", "get=1"]
    );
    assert_eq!(
        client.call(&[b"LATENCY", b"HISTOGRAM", b"nope", b"incr"]),
        array(vec![])
    );
}

#[test]
fn histogram_of_a_container_gives_its_subcommands() {
    let server = Server::start();
    let mut client = Client::new(&server);
    client.call(&[b"CLIENT", b"ID"]);
    client.call(&[b"CLIENT", b"ID"]);
    client.call(&[b"CLIENT", b"GETNAME"]);
    error_starts_with(client.call(&[b"CLIENT"]), b"ERR wrong number");
    assert_eq!(
        histogram(&mut client, &[b"Client"]),
        ["client|getname=1", "client|id=2"]
    );
    assert_eq!(
        histogram(&mut client, &[b"CLIENT|ID", b"client|info"]),
        ["client|id=2"]
    );
    let partial = [b"client|".as_slice(), b"client|nope", b"client|id|x"];
    assert!(histogram(&mut client, &partial).is_empty());

    // COMMAND also runs without a subcommand.
    client.call(&[b"COMMAND"]);
    client.call(&[b"COMMAND", b"COUNT"]);
    assert_eq!(
        histogram(&mut client, &[b"command"]),
        ["command=1", "command|count=1"]
    );
}

#[test]
fn queued_commands_enter_the_histogram_when_they_execute() {
    let server = Server::start();
    let mut client = Client::new(&server);
    assert_eq!(client.call(&[b"MULTI"]), ok());
    assert_eq!(client.call(&[b"GET", b"k"]), queued());
    assert_eq!(client.call(&[b"DISCARD"]), ok());
    assert_eq!(
        histogram(&mut client, &[b"get", b"multi", b"discard"]),
        ["multi=1", "discard=1"]
    );

    assert_eq!(client.call(&[b"MULTI"]), ok());
    assert_eq!(client.call(&[b"GET", b"k"]), queued());
    // Nothing waits inside MULTI, so BLPOP has a time of its own there.
    assert_eq!(client.call(&[b"BLPOP", b"empty", b"1"]), queued());
    let command = [b"LATENCY".as_slice(), b"HISTOGRAM", b"get", b"blpop"];
    assert_eq!(client.call(&command), queued());
    let Reply::Array(Some(replies)) = client.call(&[b"EXEC"]) else {
        panic!("expected the replies of the transaction");
    };
    assert_eq!(replies[..2], [Reply::Bulk(None), Reply::Array(None)]);
    assert_eq!(histogram_calls(&replies[2]), ["get=1", "blpop=1"]);
    assert_eq!(histogram(&mut client, &[b"exec"]), ["exec=1"]);
}

#[test]
fn commands_that_can_block_have_no_histogram_outside_multi() {
    let server = Server::start();
    let mut client = Client::new(&server);
    client.call(&[b"BLPOP", b"empty", b"0.02"]);
    client.call(&[b"XREAD", b"BLOCK", b"20", b"STREAMS", b"s", b"0"]);
    client.call(&[b"XREAD", b"STREAMS", b"s", b"0"]);
    assert_eq!(
        counts(&mut client),
        expected(&[("blpop", (1, 0, 0)), ("xread", (2, 0, 0))])
    );
    // Only the XREAD without BLOCK has a time.
    assert_eq!(histogram(&mut client, &[b"blpop", b"xread"]), ["xread=1"]);
    assert_eq!(
        percentile_rows(&info(&mut client, &[b"latencystats"])),
        ["info", "latency|histogram", "xread"]
    );
}

#[test]
fn resetstat_clears_the_histograms_then_counts_itself() {
    let server = Server::start();
    let mut client = Client::new(&server);
    client.call(&[b"SET", b"k", b"v"]);
    client.call(&[b"GET", b"k"]);
    reset(&mut client);
    assert_eq!(histogram(&mut client, &[]), ["config|resetstat=1"]);
    client.call(&[b"GET", b"k"]);
    assert_eq!(histogram(&mut client, &[b"get", b"set"]), ["get=1"]);
    assert_eq!(
        percentile_rows(&info(&mut client, &[b"latencystats"])),
        ["config|resetstat", "get", "latency|histogram"]
    );
}

#[test]
fn latencystats_is_opt_in_and_follows_commandstats() {
    let server = Server::start();
    let mut client = Client::new(&server);
    assert_eq!(info(&mut client, &[b"latencystats"]), "# Latencystats\r\n");
    client.call(&[b"SET", b"k", b"v"]);
    for sections in [
        vec![],
        vec![b"default".as_slice()],
        vec![b"stats", b"commandstats"],
    ] {
        assert!(!info(&mut client, &sections).contains("# Latencystats"));
    }
    for sections in [
        vec![b"LatencyStats".as_slice()],
        vec![b"all"],
        vec![b"everything"],
    ] {
        let report = info(&mut client, &sections);
        assert_eq!(report.matches("# Latencystats\r\n").count(), 1);
        assert_eq!(percentile_rows(&report), ["info", "set"]);
    }
    let report = info(
        &mut client,
        &[b"keyspace", b"latencystats", b"commandstats"],
    );
    let layout: Vec<_> = report
        .lines()
        .filter(|line| line.is_empty() || line.starts_with('#'))
        .collect();
    assert_eq!(
        layout,
        ["# Commandstats", "", "# Latencystats", "", "# Keyspace"]
    );
}
