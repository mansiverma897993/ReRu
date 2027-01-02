#![forbid(unsafe_code)]
// SPDX-License-Identifier: AGPL-3.0-only
#[path = "common/client.rs"]
#[allow(dead_code)]
mod client;
#[allow(dead_code)]
mod common;

use client::{array, ok, Client, Reply};
use common::Server;

fn bulk(value: &[u8]) -> Reply {
    Reply::Bulk(Some(value.to_vec()))
}

fn enable_every_command(client: &mut Client) {
    assert_eq!(
        client.call(&[b"CONFIG", b"SET", b"slowlog-log-slower-than", b"0"]),
        ok()
    );
    assert_eq!(client.call(&[b"SLOWLOG", b"RESET"]), ok());
}

fn entries(reply: Reply) -> Vec<Reply> {
    match reply {
        Reply::Array(Some(entries)) => entries,
        other => panic!("expected an array of slowlog entries, got {other:?}"),
    }
}

fn fields(entry: &Reply) -> &[Reply] {
    match entry {
        Reply::Array(Some(fields)) => fields,
        other => panic!("expected a slowlog entry array, got {other:?}"),
    }
}

fn args(entry: &Reply) -> Vec<Vec<u8>> {
    let fields = fields(entry);
    match &fields[3] {
        Reply::Array(Some(args)) => args
            .iter()
            .map(|arg| match arg {
                Reply::Bulk(Some(value)) => value.clone(),
                other => panic!("expected a bulk argument, got {other:?}"),
            })
            .collect(),
        other => panic!("expected an argument array, got {other:?}"),
    }
}

#[test]
fn slowlog_records_commands_with_client_metadata() {
    let server = Server::start();
    let mut client = Client::new(&server);
    assert_eq!(client.call(&[b"CLIENT", b"SETNAME", b"tester"]), ok());
    enable_every_command(&mut client);
    assert_eq!(client.call(&[b"SET", b"key", b"value"]), ok());

    // RESET clears the enabling CONFIG SET entry and then logs itself.
    let recorded = entries(client.call(&[b"SLOWLOG", b"GET", b"-1"]));
    assert_eq!(recorded.len(), 2);
    let newest = fields(&recorded[0]);
    assert_eq!(newest.len(), 6);
    assert!(matches!(newest[0], Reply::Integer(id) if id >= 0));
    assert!(matches!(newest[1], Reply::Integer(timestamp) if timestamp > 0));
    assert!(matches!(newest[2], Reply::Integer(duration) if duration >= 0));
    assert_eq!(
        args(&recorded[0]),
        vec![b"SET".to_vec(), b"key".to_vec(), b"value".to_vec()]
    );
    match &newest[4] {
        Reply::Bulk(Some(address)) => {
            assert!(
                address.starts_with(b"127.0.0.1:"),
                "unexpected address {address:?}"
            );
        }
        other => panic!("expected a client address, got {other:?}"),
    }
    assert_eq!(newest[5], bulk(b"tester"));
    assert_eq!(
        args(&recorded[1]),
        vec![b"SLOWLOG".to_vec(), b"RESET".to_vec()]
    );
}

#[test]
fn slowlog_get_count_rules_and_errors_match_redis() {
    let server = Server::start();
    let mut client = Client::new(&server);
    enable_every_command(&mut client);
    assert_eq!(client.call(&[b"SET", b"key", b"value"]), ok());

    assert_eq!(client.call(&[b"SLOWLOG", b"GET", b"0"]), array(vec![]));
    assert_eq!(entries(client.call(&[b"SLOWLOG", b"GET", b"1"])).len(), 1);
    assert!(matches!(
        client.call(&[b"SLOWLOG", b"GET"]),
        Reply::Array(Some(_))
    ));
    for count in [b"x".as_slice(), b"1.5", b"-2"] {
        assert_eq!(
            client.call(&[b"SLOWLOG", b"GET", count]),
            Reply::Error(b"ERR count should be greater than or equal to -1".to_vec())
        );
    }
    assert_eq!(
        client.call(&[b"SLOWLOG"]),
        Reply::Error(b"ERR wrong number of arguments for 'slowlog' command".to_vec())
    );
    assert_eq!(
        client.call(&[b"SLOWLOG", b"LEN", b"extra"]),
        Reply::Error(b"ERR wrong number of arguments for 'slowlog|len' command".to_vec())
    );
    assert_eq!(
        client.call(&[b"SLOWLOG", b"RESET", b"extra"]),
        Reply::Error(b"ERR wrong number of arguments for 'slowlog|reset' command".to_vec())
    );
    assert_eq!(
        client.call(&[b"SLOWLOG", b"BOGUS"]),
        Reply::Error(b"ERR unknown subcommand 'BOGUS'. Try SLOWLOG HELP.".to_vec())
    );
}

#[test]
fn slowlog_is_bounded_by_max_len_and_ids_keep_counting() {
    let server = Server::start();
    let mut client = Client::new(&server);
    assert_eq!(
        client.call(&[b"CONFIG", b"SET", b"slowlog-max-len", b"2"]),
        ok()
    );
    enable_every_command(&mut client);
    assert_eq!(client.call(&[b"SET", b"a", b"1"]), ok());
    assert_eq!(client.call(&[b"SET", b"b", b"2"]), ok());

    // The reset entry was trimmed by the two later SET commands.
    let recorded = entries(client.call(&[b"SLOWLOG", b"GET", b"-1"]));
    assert_eq!(recorded.len(), 2);
    assert_eq!(args(&recorded[0])[1], b"b".to_vec());
    assert_eq!(args(&recorded[1])[1], b"a".to_vec());

    let before = match fields(&recorded[0])[0] {
        Reply::Integer(id) => id,
        ref other => panic!("expected an id, got {other:?}"),
    };
    assert_eq!(client.call(&[b"SLOWLOG", b"RESET"]), ok());
    let after = entries(client.call(&[b"SLOWLOG", b"GET", b"-1"]));
    assert_eq!(after.len(), 1);
    assert!(matches!(fields(&after[0])[0], Reply::Integer(id) if id > before));

    // A zero max length keeps existing entries but records nothing new.
    assert_eq!(
        client.call(&[b"CONFIG", b"SET", b"slowlog-max-len", b"0"]),
        ok()
    );
    assert_eq!(client.call(&[b"SET", b"c", b"3"]), ok());
    let first = client.call(&[b"SLOWLOG", b"LEN"]);
    assert_eq!(client.call(&[b"SLOWLOG", b"LEN"]), first);
}

#[test]
fn negative_threshold_disables_the_slowlog() {
    let server = Server::start();
    let mut client = Client::new(&server);
    assert_eq!(
        client.call(&[b"CONFIG", b"SET", b"slowlog-log-slower-than", b"-1"]),
        ok()
    );
    assert_eq!(
        client.call(&[b"CONFIG", b"GET", b"slowlog-log-slower-than"]),
        array(vec![bulk(b"slowlog-log-slower-than"), bulk(b"-1")])
    );
    assert_eq!(client.call(&[b"SLOWLOG", b"RESET"]), ok());
    assert_eq!(client.call(&[b"GET", b"missing"]), Reply::Bulk(None));
    assert_eq!(client.call(&[b"SLOWLOG", b"LEN"]), Reply::Integer(0));
    assert_eq!(client.call(&[b"SLOWLOG", b"GET", b"-1"]), array(vec![]));
}

#[test]
fn slowlog_config_defaults_and_validation() {
    let server = Server::start();
    let mut client = Client::new(&server);
    assert_eq!(
        client.call(&[
            b"CONFIG",
            b"GET",
            b"slowlog-log-slower-than",
            b"slowlog-max-len"
        ]),
        array(vec![
            bulk(b"slowlog-max-len"),
            bulk(b"128"),
            bulk(b"slowlog-log-slower-than"),
            bulk(b"10000"),
        ])
    );
    for (name, value) in [
        (b"slowlog-max-len".as_slice(), b"-1".as_slice()),
        (b"slowlog-max-len", b"fast"),
        (b"slowlog-log-slower-than", b"fast"),
    ] {
        assert!(matches!(
            client.call(&[b"CONFIG", b"SET", name, value]),
            Reply::Error(_)
        ));
    }
    assert_eq!(
        client.call(&[b"CONFIG", b"SET", b"slowlog-max-len", b"4"]),
        ok()
    );
    assert_eq!(
        client.call(&[b"CONFIG", b"GET", b"slowlog-max-len"]),
        array(vec![bulk(b"slowlog-max-len"), bulk(b"4")])
    );
}

#[test]
fn slowlog_truncates_long_arguments_and_argument_lists() {
    let server = Server::start();
    let mut client = Client::new(&server);
    enable_every_command(&mut client);

    assert_eq!(client.call(&[b"SET", b"big", &[b'x'; 200]]), ok());
    let recorded = entries(client.call(&[b"SLOWLOG", b"GET", b"1"]));
    let set_args = args(&recorded[0]);
    assert_eq!(set_args[0], b"SET".to_vec());
    assert_eq!(
        set_args[2],
        [vec![b'x'; 128], b" ... (72 more bytes)".to_vec()].concat()
    );

    let keys: Vec<Vec<u8>> = (0..40)
        .map(|index| format!("k{index}").into_bytes())
        .collect();
    let mut command: Vec<&[u8]> = vec![b"DEL"];
    command.extend(keys.iter().map(Vec::as_slice));
    assert_eq!(client.call(&command), Reply::Integer(0));

    let recorded = entries(client.call(&[b"SLOWLOG", b"GET", b"1"]));
    let del_args = args(&recorded[0]);
    assert_eq!(del_args.len(), 32);
    assert_eq!(del_args[31], b"... (10 more arguments)".to_vec());
}

#[test]
fn config_resetstat_keeps_slowlog_entries() {
    let server = Server::start();
    let mut client = Client::new(&server);
    enable_every_command(&mut client);
    assert_eq!(client.call(&[b"SET", b"a", b"1"]), ok());
    assert_eq!(client.call(&[b"CONFIG", b"RESETSTAT"]), ok());
    // RESET, SET a, and CONFIG RESETSTAT are retained.
    assert_eq!(client.call(&[b"SLOWLOG", b"LEN"]), Reply::Integer(3));
}
