// SPDX-License-Identifier: AGPL-3.0-only
#[path = "common/client.rs"]
#[allow(dead_code)]
mod client;
#[allow(dead_code)]
mod common;
use client::{array, integer, ok, queued, Client, Reply};
use common::Server;
use std::collections::{BTreeSet, HashMap};
use std::io::{Read, Write};
use std::time::{Duration, Instant};

fn bulk(bytes: &[u8]) -> Reply {
    Reply::Bulk(Some(bytes.to_vec()))
}

fn list_reply(client: &mut Client, args: &[&[u8]]) -> Vec<u8> {
    let mut command = vec![b"CLIENT".as_slice(), b"LIST"];
    command.extend_from_slice(args);
    let Reply::Bulk(Some(payload)) = client.call(&command) else {
        panic!("expected CLIENT LIST bulk string");
    };
    payload
}

fn client_rows(payload: &[u8]) -> Vec<HashMap<&str, &str>> {
    assert!(payload.is_empty() || payload.ends_with(b"\n"));
    std::str::from_utf8(payload)
        .unwrap()
        .lines()
        .map(|line| {
            let fields: HashMap<_, _> = line
                .split(' ')
                .map(|field| field.split_once('=').unwrap())
                .collect();
            assert_eq!(fields.len(), 13, "{line}");
            fields
        })
        .collect()
}

fn client_id_string(client: &mut Client) -> String {
    let Reply::Integer(id) = client.call(&[b"CLIENT", b"ID"]) else {
        panic!("expected client ID");
    };
    id.to_string()
}

#[test]
fn client_list_reports_names_activity_and_transaction_state() {
    let server = Server::start();
    let mut control = Client::new(&server);
    let mut first = Client::new(&server);
    let mut second = Client::new(&server);
    let first_id = client_id_string(&mut first);
    let second_id = client_id_string(&mut second);
    assert_eq!(first.call(&[b"CLIENT", b"SETNAME", b"alpha"]), ok());
    assert_eq!(second.call(&[b"CLIENT", b"SETNAME", b"beta"]), ok());
    assert_eq!(second.call(&[b"MULTI"]), ok());
    assert_eq!(second.call(&[b"SET", b"key", b"value"]), queued());

    let payload = list_reply(&mut control, &[]);
    let rows = client_rows(&payload);
    let alpha = rows.iter().find(|row| row["id"] == first_id).unwrap();
    let beta = rows.iter().find(|row| row["id"] == second_id).unwrap();
    assert_eq!(
        (alpha["name"], alpha["cmd"], alpha["multi"]),
        ("alpha", "client|setname", "-1")
    );
    assert_eq!(
        (beta["name"], beta["cmd"], beta["multi"]),
        ("beta", "set", "1")
    );
    for row in [alpha, beta] {
        assert!(row["addr"].parse::<std::net::SocketAddr>().is_ok());
        assert_eq!(row["laddr"], format!("127.0.0.1:{}", server.port));
        assert!(row["age"].parse::<u64>().unwrap() >= row["idle"].parse::<u64>().unwrap());
        for (field, expected) in [
            ("db", "0"),
            ("sub", "0"),
            ("psub", "0"),
            ("user", "default"),
            ("resp", "2"),
        ] {
            assert_eq!(row[field], expected);
        }
    }

    let payload = list_reply(
        &mut control,
        &[
            b"ID",
            second_id.as_bytes(),
            b"0",
            first_id.as_bytes(),
            first_id.as_bytes(),
        ],
    );
    assert_eq!(
        client_rows(&payload)
            .iter()
            .map(|row| row["id"])
            .collect::<Vec<_>>(),
        [&second_id, &first_id, &first_id]
    );
    assert_eq!(second.call(&[b"RESET"]), Reply::Simple(b"RESET".to_vec()));
    let payload = list_reply(&mut control, &[b"ID", second_id.as_bytes()]);
    let row = &client_rows(&payload)[0];
    assert_eq!((row["name"], row["multi"], row["cmd"]), ("", "-1", "reset"));
}

#[test]
fn client_list_filters_types_and_removes_closed_connections() {
    let server = Server::start();
    let mut control = Client::new(&server);
    let mut subscriber = Client::new(&server);
    let id = client_id_string(&mut subscriber);
    assert_eq!(
        subscriber.call(&[b"SUBSCRIBE", b"events"]),
        array(vec![bulk(b"subscribe"), bulk(b"events"), integer(1)])
    );
    assert_eq!(
        subscriber.call(&[b"PSUBSCRIBE", b"events:*"]),
        array(vec![bulk(b"psubscribe"), bulk(b"events:*"), integer(2)])
    );
    let payload = list_reply(&mut control, &[b"TYPE", b"pubsub"]);
    let rows = client_rows(&payload);
    assert_eq!(rows.len(), 1);
    assert_eq!(
        (rows[0]["id"], rows[0]["sub"], rows[0]["psub"]),
        (id.as_str(), "1", "1")
    );
    let payload = list_reply(&mut control, &[b"TYPE", b"normal"]);
    assert!(client_rows(&payload).iter().all(|row| row["id"] != id));

    let mut replica = server.connect().unwrap();
    replica.write_all(b"*1\r\n$8\r\nREPLSYNC\r\n").unwrap();
    let mut length = [0; 8];
    replica.read_exact(&mut length).unwrap();
    let mut snapshot = vec![0; u64::from_be_bytes(length) as usize];
    replica.read_exact(&mut snapshot).unwrap();
    let payload = list_reply(&mut control, &[b"TYPE", b"replica"]);
    let rows = client_rows(&payload);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["cmd"], "replsync");
    let replica_id = rows[0]["id"];
    assert_eq!(list_reply(&mut control, &[b"TYPE", b"master"]), b"");
    drop(replica);
    assert_eq!(subscriber.call(&[b"QUIT"]), ok());
    subscriber.assert_closed();
    let deadline = Instant::now() + Duration::from_secs(3);
    while !list_reply(&mut control, &[b"ID", id.as_bytes(), replica_id.as_bytes()]).is_empty() {
        assert!(
            Instant::now() < deadline,
            "closed clients remain registered"
        );
        std::thread::sleep(Duration::from_millis(10));
    }

    assert_eq!(
        control.call(&[b"CLIENT", b"LIST", b"TYPE", b"invalid"]),
        Reply::Error(b"ERR Unknown client type 'invalid'".to_vec())
    );
    assert_eq!(
        control.call(&[b"CLIENT", b"LIST", b"ID", b"01"]),
        Reply::Error(b"ERR Invalid client ID".to_vec())
    );
    assert_eq!(
        control.call(&[b"CLIENT", b"LIST", b"TYPE"]),
        Reply::Error(b"ERR syntax error".to_vec())
    );
}
fn command_entry(name: &[u8], arity: i64, keys: (i64, i64, i64), subcommands: Vec<Reply>) -> Reply {
    array(vec![
        bulk(name),
        integer(arity),
        array(vec![]),
        integer(keys.0),
        integer(keys.1),
        integer(keys.2),
        array(vec![]),
        array(vec![]),
        array(vec![]),
        array(subcommands),
    ])
}
fn listed_commands(entries: &[Reply], names: &mut Vec<Vec<Vec<u8>>>) {
    for entry in entries {
        let Reply::Array(Some(fields)) = entry else {
            panic!("invalid COMMAND entry: {entry:?}")
        };
        let Reply::Bulk(Some(name)) = &fields[0] else {
            panic!("missing command name: {entry:?}")
        };
        names.push(name.split(|byte| *byte == b'|').map(Vec::from).collect());
        let Reply::Array(Some(children)) = &fields[9] else {
            panic!("missing subcommands: {entry:?}")
        };
        listed_commands(children, names);
    }
}
fn command_list_names(c: &mut Client, args: &[&[u8]]) -> BTreeSet<String> {
    let mut command = vec![b"COMMAND".as_slice(), b"LIST"];
    command.extend_from_slice(args);
    let Reply::Array(Some(names)) = c.call(&command) else {
        panic!("COMMAND LIST must return an array")
    };
    names
        .into_iter()
        .map(|name| {
            let Reply::Bulk(Some(bytes)) = name else {
                panic!("COMMAND LIST entries must be bulk strings")
            };
            String::from_utf8(bytes).unwrap()
        })
        .collect()
}
fn reset() -> Reply {
    Reply::Simple(b"RESET".to_vec())
}
fn pong() -> Reply {
    Reply::Simple(b"PONG".to_vec())
}
fn noauth() -> Reply {
    Reply::Error(b"NOAUTH Authentication required.".to_vec())
}
fn field<'a>(reply: &'a Reply, name: &[u8]) -> &'a Reply {
    let Reply::Array(Some(fields)) = reply else {
        panic!("expected map: {reply:?}")
    };
    &fields
        .as_chunks::<2>()
        .0
        .iter()
        .find(|pair| pair[0] == bulk(name))
        .unwrap()[1]
}
fn info(c: &mut Client) -> String {
    let Reply::Bulk(Some(bytes)) = c.call(&[b"CLIENT", b"INFO"]) else {
        panic!()
    };
    String::from_utf8(bytes).unwrap()
}

#[test]
fn command_introspection_reports_dispatch_metadata_and_unknown_names_in_place() {
    let server = Server::start();
    let mut c = Client::new(&server);

    let all_info = c.call(&[b"COMMAND", b"INFO"]);
    assert_eq!(all_info, c.call(&[b"COMMAND"]));
    let Reply::Array(Some(commands)) = c.call(&[b"COMMAND"]) else {
        panic!("COMMAND must return an array")
    };
    assert_eq!(
        c.call(&[b"COMMAND", b"COUNT"]),
        integer(commands.len() as i64)
    );
    assert_eq!(
        c.call(&[b"COMMAND", b"INFO", b"GET"]),
        array(vec![command_entry(b"get", 2, (1, 1, 1), vec![])])
    );
    assert_eq!(
        c.call(&[b"COMMAND", b"INFO", b"CLIENT"]),
        array(vec![command_entry(
            b"client",
            -2,
            (0, 0, 0),
            vec![
                command_entry(b"client|getname", 2, (0, 0, 0), vec![]),
                command_entry(b"client|help", 2, (0, 0, 0), vec![]),
                command_entry(b"client|id", 2, (0, 0, 0), vec![]),
                command_entry(b"client|info", 2, (0, 0, 0), vec![]),
                command_entry(b"client|kill", -3, (0, 0, 0), vec![]),
                command_entry(b"client|list", -2, (0, 0, 0), vec![]),
                command_entry(b"client|reply", 3, (0, 0, 0), vec![]),
                command_entry(b"client|setinfo", 4, (0, 0, 0), vec![]),
                command_entry(b"client|setname", 3, (0, 0, 0), vec![]),
                command_entry(b"client|unblock", -3, (0, 0, 0), vec![]),
            ],
        )])
    );
    assert_eq!(
        c.call(&[b"COMMAND", b"INFO", b"OBJECT"]),
        array(vec![command_entry(
            b"object",
            -2,
            (0, 0, 0),
            vec![
                command_entry(b"object|encoding", 3, (2, 2, 1), vec![]),
                command_entry(b"object|refcount", 3, (2, 2, 1), vec![]),
            ],
        )])
    );
    assert_eq!(
        c.call(&[b"COMMAND", b"INFO", b"MEMORY"]),
        array(vec![command_entry(
            b"memory",
            -2,
            (0, 0, 0),
            vec![command_entry(b"memory|usage", -3, (2, 2, 1), vec![])],
        )])
    );
    assert_eq!(
        c.call(&[b"COMMAND", b"INFO", b"GET", b"not-a-command", b"PING"]),
        array(vec![
            command_entry(b"get", 2, (1, 1, 1), vec![]),
            Reply::Bulk(None),
            command_entry(b"ping", -1, (0, 0, 0), vec![]),
        ])
    );
    assert!(commands
        .iter()
        .all(|command| { matches!(command, Reply::Array(Some(fields)) if fields.len() == 10) }));
    assert_eq!(
        c.call(&[b"COMMAND", b"FOO"]),
        Reply::Error(b"ERR unknown subcommand 'FOO'. Try COMMAND HELP.".to_vec())
    );
    assert_eq!(c.call(&[b"CONFIG", b"RESETSTAT"]), ok());
}

#[test]
fn command_list_filters_names_and_matches_metadata_inventory() {
    let server = Server::start();
    let mut c = Client::new(&server);

    assert_eq!(
        c.call(&[b"COMMAND", b"LIST", b"FILTERBY", b"PATTERN", b"get"]),
        array(vec![bulk(b"get")])
    );
    assert_eq!(
        c.call(&[b"COMMAND", b"LIST", b"FILTERBY", b"PATTERN", b"client|*"]),
        array(vec![
            bulk(b"client|getname"),
            bulk(b"client|help"),
            bulk(b"client|id"),
            bulk(b"client|info"),
            bulk(b"client|kill"),
            bulk(b"client|list"),
            bulk(b"client|reply"),
            bulk(b"client|setinfo"),
            bulk(b"client|setname"),
            bulk(b"client|unblock"),
        ])
    );
    assert_eq!(
        command_list_names(&mut c, &[b"filterby", b"pattern", b"config*"]),
        BTreeSet::from([
            "config".to_owned(),
            "config|get".to_owned(),
            "config|resetstat".to_owned(),
            "config|set".to_owned(),
        ])
    );
    assert_eq!(
        command_list_names(&mut c, &[b"FILTERBY", b"PATTERN", b"command*"]),
        BTreeSet::from([
            "command".to_owned(),
            "command|count".to_owned(),
            "command|info".to_owned(),
            "command|list".to_owned(),
        ])
    );
    assert_eq!(
        command_list_names(&mut c, &[b"FILTERBY", b"PATTERN", b"?et"]),
        BTreeSet::from(["get".to_owned(), "set".to_owned()])
    );
    assert_eq!(
        c.call(&[b"COMMAND", b"LIST", b"FILTERBY", b"PATTERN", b"GET"]),
        array(vec![bulk(b"get")])
    );
    assert_eq!(
        command_list_names(&mut c, &[b"FILTERBY", b"PATTERN", b"CoNfIg*"]),
        BTreeSet::from([
            "config".to_owned(),
            "config|get".to_owned(),
            "config|resetstat".to_owned(),
            "config|set".to_owned(),
        ])
    );
    assert_eq!(
        c.call(&[b"COMMAND", b"LIST", b"FILTERBY", b"PATTERN", b"non_exists*"]),
        array(vec![])
    );

    let listed = command_list_names(&mut c, &[]);
    let Reply::Array(Some(entries)) = c.call(&[b"COMMAND"]) else {
        panic!("COMMAND must return an array")
    };
    let mut names = Vec::new();
    listed_commands(&entries, &mut names);
    let advertised: BTreeSet<String> = names
        .iter()
        .map(|parts| {
            parts
                .iter()
                .map(|part| String::from_utf8(part.clone()).unwrap())
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect();
    assert_eq!(listed, advertised);
    assert!(listed.contains("command|list"));
    assert!(listed.contains("client|help"));
    assert!(listed.contains("client|list"));
    assert!(listed.contains("client"));

    for args in [
        vec![b"COMMAND".as_slice(), b"LIST", b"bad_arg"],
        vec![b"COMMAND".as_slice(), b"LIST", b"FILTERBY"],
        vec![b"COMMAND".as_slice(), b"LIST", b"FILTERBY", b"PATTERN"],
        vec![
            b"COMMAND".as_slice(),
            b"LIST",
            b"FILTERBY",
            b"PATTERN",
            b"get",
            b"extra",
        ],
        vec![b"COMMAND".as_slice(), b"LIST", b"FILTERBY", b"BAD", b"get"],
        vec![b"COMMAND".as_slice(), b"LIST", b"x", b"y", b"z"],
    ] {
        assert_eq!(
            c.call(&args),
            Reply::Error(b"ERR syntax error".to_vec()),
            "{args:?}"
        );
    }
    assert_eq!(
        c.call(&[b"COMMAND", b"LIST", b"FILTERBY", b"MODULE", b"m"]),
        Reply::Error(b"ERR COMMAND LIST FILTERBY MODULE is not supported by ReRu".to_vec())
    );
    assert_eq!(
        c.call(&[b"COMMAND", b"LIST", b"FILTERBY", b"ACLCAT", b"connection"]),
        Reply::Error(b"ERR COMMAND LIST FILTERBY ACLCAT is not supported by ReRu".to_vec())
    );
}

#[test]
fn every_advertised_command_reaches_a_dispatch_handler() {
    let server = Server::start();
    let mut c = Client::new(&server);
    let Reply::Array(Some(entries)) = c.call(&[b"COMMAND"]) else {
        panic!("COMMAND must return an array")
    };
    let mut names = Vec::new();
    listed_commands(&entries, &mut names);
    for name in names {
        let mut c = Client::new(&server);
        let args: Vec<_> = name.iter().map(Vec::as_slice).collect();
        let response = c.call(&args);
        assert!(
            !matches!(&response, Reply::Error(error) if error.starts_with(b"ERR unknown command")),
            "{} was advertised but rejected by the dispatcher: {response:?}",
            String::from_utf8_lossy(&name[0])
        );
    }
}

#[test]
fn connection_ids_names_library_metadata_and_resp2_handshake_are_isolated() {
    let server = Server::start();
    let mut c = Client::new(&server);
    let mut other = Client::new(&server);
    let id = c.call(&[b"CLIENT", b"ID"]);
    assert!(matches!(id, Reply::Integer(n) if n > 0));
    assert_ne!(id, other.call(&[b"CLIENT", b"ID"]));
    assert_eq!(c.call(&[b"CLIENT", b"GETNAME"]), Reply::Bulk(None));
    assert_eq!(c.call(&[b"CLIENT", b"SETNAME", b"worker-1"]), ok());
    assert_eq!(
        c.call(&[b"CLIENT", b"SETINFO", b"lib-name", b"rust-client"]),
        ok()
    );
    assert_eq!(c.call(&[b"CLIENT", b"SETINFO", b"LIB-VER", b"1.2.3"]), ok());
    assert_eq!(other.call(&[b"CLIENT", b"GETNAME"]), Reply::Bulk(None));
    let metadata = info(&mut c);
    for expected in [
        "name=worker-1",
        "lib-name=rust-client",
        "lib-ver=1.2.3",
        "db=0",
        "resp=2",
        "user=default",
        "addr=127.0.0.1:",
    ] {
        assert!(metadata.contains(expected), "{metadata}");
    }
    let hello = c.call(&[b"HELLO", b"2", b"SETNAME", b"pool"]);
    assert_eq!(field(&hello, b"id"), &id);
    assert_eq!(field(&hello, b"server"), &bulk(b"reru"));
    assert_eq!(field(&hello, b"proto"), &integer(2));
    assert_eq!(field(&hello, b"modules"), &array(vec![]));
    assert_eq!(c.call(&[b"CLIENT", b"GETNAME"]), bulk(b"pool"));
    for bad in [
        b"space name".as_slice(),
        b"line\r\n",
        b"\0",
        b"\xff",
        b"\x7f",
    ] {
        assert!(matches!(
            c.call(&[b"CLIENT", b"SETNAME", bad]),
            Reply::Error(_)
        ));
        assert!(matches!(
            c.call(&[b"CLIENT", b"SETINFO", b"LIB-NAME", bad]),
            Reply::Error(_)
        ));
    }
    assert_eq!(c.call(&[b"CLIENT", b"GETNAME"]), bulk(b"pool"));
    assert!(info(&mut c).contains("lib-name=rust-client"));
    assert_eq!(c.call(&[b"RESET"]), reset());
    assert_eq!(c.call(&[b"CLIENT", b"ID"]), id);
    assert_eq!(c.call(&[b"CLIENT", b"GETNAME"]), Reply::Bulk(None));
    assert!(info(&mut c).contains("lib-ver=1.2.3"));
    c.call(&[b"CLIENT", b"SETINFO", b"LIB-NAME", b""]);
    assert!(info(&mut c).contains("lib-name= lib-ver="));
    assert_eq!(c.call(&[b"CLIENT", b"SETNAME", b""]), ok());
    assert_eq!(c.call(&[b"SELECT", b"0"]), ok());
    assert!(matches!(c.call(&[b"SELECT", b"1"]), Reply::Error(_)));
    assert!(matches!(c.call(&[b"SELECT", b"invalid"]), Reply::Error(_)));
    assert!(matches!(c.call(&[b"HELLO", b"3"]), Reply::Error(e) if e.starts_with(b"NOPROTO")));
    assert_eq!(field(&c.call(&[b"HELLO"]), b"proto"), &integer(2));
}

#[test]
fn hello_auth_validation_is_atomic_and_reset_requires_reauthentication() {
    let server = Server::start_with(&["--requirepass", "secret"]);
    let mut c = Client::new(&server);
    assert!(matches!(c.call(&[b"HELLO"]), Reply::Error(e) if e.starts_with(b"NOAUTH")));
    assert_eq!(c.call(&[b"CLIENT", b"ID"]), noauth());
    assert_eq!(c.call(&[b"RESET"]), reset());
    for command in [
        vec![
            b"HELLO".as_slice(),
            b"2",
            b"AUTH",
            b"default",
            b"secret",
            b"SETNAME",
            b"bad name",
        ],
        vec![
            b"HELLO".as_slice(),
            b"2",
            b"AUTH",
            b"default",
            b"secret",
            b"UNKNOWN",
        ],
        vec![b"HELLO".as_slice(), b"3", b"AUTH", b"default", b"secret"],
        vec![b"HELLO".as_slice(), b"2", b"AUTH", b"default"],
    ] {
        assert!(matches!(c.call(&command), Reply::Error(_)));
        assert_eq!(c.call(&[b"PING"]), noauth());
    }
    let hello = c.call(&[
        b"HELLO", b"2", b"AUTH", b"default", b"secret", b"SETNAME", b"authed",
    ]);
    let id = c.call(&[b"CLIENT", b"ID"]);
    assert_eq!(field(&hello, b"id"), &id);
    assert_eq!(c.call(&[b"PING"]), pong());
    assert!(
        matches!(c.call(&[b"HELLO", b"2", b"AUTH", b"default", b"wrong", b"SETNAME", b"changed"]), Reply::Error(e) if e.starts_with(b"WRONGPASS"))
    );
    assert_eq!(c.call(&[b"CLIENT", b"GETNAME"]), bulk(b"authed"));
    assert_eq!(c.call(&[b"PING"]), pong());
    assert_eq!(c.call(&[b"RESET"]), reset());
    assert_eq!(c.call(&[b"PING"]), noauth());
    assert_eq!(c.call(&[b"AUTH", b"secret"]), ok());
    assert_eq!(c.call(&[b"CLIENT", b"ID"]), id);
    assert_eq!(c.call(&[b"CLIENT", b"GETNAME"]), Reply::Bulk(None));
}

#[test]
fn reset_discards_transactions_errors_and_watch_registrations() {
    let server = Server::start();
    let mut c = Client::new(&server);
    let mut other = Client::new(&server);
    c.call(&[b"WATCH", b"k"]);
    c.call(&[b"MULTI"]);
    c.call(&[b"SET", b"k", b"queued"]);
    assert!(matches!(c.call(&[b"UNKNOWN"]), Reply::Error(_)));
    assert_eq!(c.call(&[b"RESET"]), reset());
    assert_eq!(c.call(&[b"GET", b"k"]), Reply::Bulk(None));
    other.call(&[b"SET", b"k", b"v"]);
    c.call(&[b"MULTI"]);
    c.call(&[b"GET", b"k"]);
    assert_eq!(c.call(&[b"EXEC"]), array(vec![bulk(b"v")]));
    c.call(&[b"MULTI"]);
    assert!(matches!(c.call(&[b"RESET", b"invalid"]), Reply::Error(_)));
    assert!(matches!(c.call(&[b"EXEC"]), Reply::Error(e) if e.starts_with(b"EXECABORT")));
    assert_eq!(c.call(&[b"PING"]), pong());
}

#[test]
fn reset_leaves_pubsub_without_extra_replies_or_remaining_listeners() {
    let server = Server::start();
    let mut c = Client::new(&server);
    let mut publisher = Client::new(&server);
    c.call(&[b"SUBSCRIBE", b"channel"]);
    c.call(&[b"PSUBSCRIBE", b"chan*"]);
    assert!(matches!(c.call(&[b"CLIENT", b"ID"]), Reply::Error(_)));
    assert_eq!(c.call(&[b"RESET"]), reset());
    assert_eq!(
        publisher.call(&[b"PUBLISH", b"channel", b"payload"]),
        integer(0)
    );
    assert_eq!(publisher.call(&[b"PUBSUB", b"NUMPAT"]), integer(0));
    assert_eq!(c.call(&[b"PING"]), pong());
    assert_eq!(
        c.call(&[b"SUBSCRIBE", b"again"]),
        array(vec![bulk(b"subscribe"), bulk(b"again"), integer(1)])
    );
    assert_eq!(c.call(&[b"RESET"]), reset());
    assert_eq!(c.call(&[b"SET", b"after-reset", b"v"]), ok());
}

#[test]
fn connection_commands_queue_and_do_not_modify_watched_dataset_keys() {
    let server = Server::start();
    let mut c = Client::new(&server);
    let mut other = Client::new(&server);
    c.call(&[b"WATCH", b"k"]);
    other.call(&[b"CLIENT", b"SETNAME", b"k"]);
    c.call(&[b"MULTI"]);
    assert_eq!(c.call(&[b"CLIENT", b"SETNAME", b"queued"]), queued());
    assert_eq!(c.call(&[b"CLIENT", b"GETNAME"]), queued());
    assert_eq!(c.call(&[b"SELECT", b"0"]), queued());
    assert_eq!(c.call(&[b"EXEC"]), array(vec![ok(), bulk(b"queued"), ok()]));
    c.call(&[b"MULTI"]);
    c.call(&[b"CLIENT", b"SETNAME", b"bad name"]);
    c.call(&[b"HELLO", b"2", b"SETNAME", b"after-error"]);
    let Reply::Array(Some(results)) = c.call(&[b"EXEC"]) else {
        panic!()
    };
    assert!(matches!(results[0], Reply::Error(_)));
    assert_eq!(field(&results[1], b"proto"), &integer(2));
    assert_eq!(c.call(&[b"CLIENT", b"GETNAME"]), bulk(b"after-error"));
    c.call(&[b"MULTI"]);
    assert!(matches!(c.call(&[b"CLIENT", b"SETNAME"]), Reply::Error(_)));
    assert!(matches!(c.call(&[b"EXEC"]), Reply::Error(e) if e.starts_with(b"EXECABORT")));
}

#[test]
fn replica_reports_role_and_accepts_connection_metadata() {
    let primary = Server::start();
    let replica = Server::start_with(&["--replicaof", "127.0.0.1", &primary.port.to_string()]);
    let mut c = Client::new(&replica);
    assert_eq!(field(&c.call(&[b"HELLO"]), b"role"), &bulk(b"replica"));
    assert_eq!(
        field(&c.call(&[b"HELLO", b"2"]), b"role"),
        &bulk(b"replica")
    );
    assert_eq!(c.call(&[b"CLIENT", b"SETNAME", b"reader"]), ok());
    assert_eq!(c.call(&[b"SELECT", b"0"]), ok());
    assert_eq!(c.call(&[b"RESET"]), reset());
    assert!(matches!(c.call(&[b"SET", b"k", b"v"]), Reply::Error(e) if e.starts_with(b"READONLY")));
    assert!(matches!(
        c.call(&[b"HGETEX", b"h", b"FIELDS", b"1", b"f", b"EX", b"10"]),
        Reply::Error(e) if e.starts_with(b"READONLY")
    ));
    assert!(matches!(
        c.call(&[b"HGETEX", b"h", b"EX", b"10", b"FIELDS", b"1", b"f"]),
        Reply::Error(e) if e.starts_with(b"READONLY")
    ));
    assert_eq!(c.call(&[b"CONFIG", b"SET", b"maxclients", b"500"]), ok());
    assert_eq!(
        c.call(&[b"CONFIG", b"GET", b"maxclients"]),
        array(vec![bulk(b"maxclients"), bulk(b"500")])
    );

    // Replicas keep their dataset when maxmemory is lowered, like Redis.
    let mut writer = Client::new(&primary);
    assert_eq!(writer.call(&[b"SET", b"replicated", b"value"]), ok());
    let until = std::time::Instant::now() + std::time::Duration::from_secs(3);
    loop {
        if c.call(&[b"GET", b"replicated"]) == bulk(b"value") {
            break;
        }
        assert!(std::time::Instant::now() < until, "replica did not sync");
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert_eq!(
        c.call(&[b"CONFIG", b"SET", b"maxmemory-policy", b"allkeys-lru"]),
        ok()
    );
    assert_eq!(c.call(&[b"CONFIG", b"SET", b"maxmemory", b"1"]), ok());
    assert_eq!(c.call(&[b"DBSIZE"]), integer(1));
    assert_eq!(c.call(&[b"GET", b"replicated"]), bulk(b"value"));
}

#[test]
fn common_connection_sequences_match_redis_reference() {
    let Ok(port) = std::env::var("RERU_REDIS_REFERENCE_PORT") else {
        return;
    };
    let server = Server::start();
    let mut ours = Client::new(&server);
    let mut redis = Client::on_port(port.parse().unwrap());
    for command in [
        vec![b"CLIENT".as_slice(), b"GETNAME"],
        vec![b"CLIENT".as_slice(), b"SETNAME", b"reference-client"],
        vec![b"CLIENT".as_slice(), b"GETNAME"],
        vec![b"SELECT".as_slice(), b"0"],
        vec![b"MULTI".as_slice()],
        vec![b"CLIENT".as_slice(), b"SETNAME", b"queued"],
        vec![b"CLIENT".as_slice(), b"GETNAME"],
        vec![b"EXEC".as_slice()],
        vec![b"RESET".as_slice()],
        vec![b"CLIENT".as_slice(), b"GETNAME"],
        vec![b"SUBSCRIBE".as_slice(), b"reru-diff:reset"],
        vec![b"RESET".as_slice()],
        vec![b"PING".as_slice()],
        vec![
            b"COMMAND".as_slice(),
            b"LIST",
            b"FILTERBY",
            b"PATTERN",
            b"get",
        ],
        vec![
            b"COMMAND".as_slice(),
            b"LIST",
            b"FILTERBY",
            b"PATTERN",
            b"GET",
        ],
        vec![b"COMMAND".as_slice(), b"LIST", b"bad_arg"],
    ] {
        assert_eq!(ours.call(&command), redis.call(&command), "{command:?}");
    }
    let ours_hello = ours.call(&[b"HELLO", b"2", b"SETNAME", b"hello"]);
    let redis_hello = redis.call(&[b"HELLO", b"2", b"SETNAME", b"hello"]);
    for key in [b"proto".as_slice(), b"mode", b"role", b"modules"] {
        assert_eq!(field(&ours_hello, key), field(&redis_hello, key));
    }
    assert_eq!(field(&ours_hello, b"id"), &ours.call(&[b"CLIENT", b"ID"]));
    assert_eq!(field(&redis_hello, b"id"), &redis.call(&[b"CLIENT", b"ID"]));
}

#[test]
fn quit_ignores_extra_arguments_and_closes() {
    use std::io::{Read, Write};
    use std::net::TcpStream;

    fn command(args: &[&[u8]]) -> Vec<u8> {
        let mut bytes = format!("*{}\r\n", args.len()).into_bytes();
        for arg in args {
            bytes.extend(format!("${}\r\n", arg.len()).as_bytes());
            bytes.extend(*arg);
            bytes.extend(b"\r\n");
        }
        bytes
    }

    fn send(server: &Server, frame: &[u8], expected: &[u8]) {
        let mut stream = TcpStream::connect(("127.0.0.1", server.port)).unwrap();
        stream
            .set_read_timeout(Some(std::time::Duration::from_secs(2)))
            .unwrap();
        stream.write_all(frame).unwrap();
        let mut reply = vec![0; expected.len()];
        stream.read_exact(&mut reply).unwrap();
        assert_eq!(reply, expected);
        let mut tail = [0u8; 1];
        assert_eq!(stream.read(&mut tail).unwrap(), 0, "connection stayed open");
    }

    let server = Server::start();
    send(&server, &command(&[b"QUIT", b"extra"]), b"+OK\r\n");
    send(&server, &command(&[b"QUIT", b"x", b"y"]), b"+OK\r\n");
    send(
        &server,
        &[command(&[b"MULTI"]), command(&[b"QUIT", b"x"])].concat(),
        b"+OK\r\n+OK\r\n",
    );
    send(
        &server,
        &[command(&[b"SUBSCRIBE", b"ch"]), command(&[b"QUIT", b"x"])].concat(),
        b"*3\r\n$9\r\nsubscribe\r\n$2\r\nch\r\n:1\r\n+OK\r\n",
    );

    let authenticated = Server::start_with(&["--requirepass", "pw"]);
    send(&authenticated, &command(&[b"QUIT", b"x"]), b"+OK\r\n");
}

#[test]
fn client_help_returns_supported_subcommands_and_checks_arity() {
    let server = Server::start();
    let mut c = Client::new(&server);

    assert_eq!(
        c.call(&[b"CLIENT", b"HELP"]),
        array(vec![
            bulk(b"CLIENT HELP"),
            bulk(b"CLIENT GETNAME"),
            bulk(b"CLIENT ID"),
            bulk(b"CLIENT INFO"),
            bulk(b"CLIENT KILL <ip:port> | ID <id> | ADDR <ip:port> | SKIPME YES|NO (filters may be combined)"),
bulk(b"CLIENT LIST [ID <id> [<id> ...] | TYPE NORMAL|MASTER|REPLICA|SLAVE|PUBSUB]"),
            bulk(b"CLIENT REPLY ON|OFF|SKIP"),
            bulk(b"CLIENT SETINFO LIB-NAME|LIB-VER <value>"),
            bulk(b"CLIENT SETNAME <name>"),
            bulk(b"CLIENT UNBLOCK <client-id> [TIMEOUT|ERROR]"),
        ])
    );

    assert_eq!(
        c.call(&[b"CLIENT", b"HELP", b"extra"]),
        Reply::Error(b"ERR wrong number of arguments for 'client|help' command".to_vec())
    );
}

#[test]
fn client_help_requires_authentication() {
    let server = Server::start_with(&["--requirepass", "secret"]);
    let mut c = Client::new(&server);

    assert_eq!(c.call(&[b"CLIENT", b"HELP"]), noauth());
    assert_eq!(c.call(&[b"AUTH", b"secret"]), ok());
    assert!(matches!(
        c.call(&[b"CLIENT", b"HELP"]),
        Reply::Array(Some(entries)) if entries.len() == 10
    ));
}

#[test]
fn client_help_queues_and_executes_in_transaction() {
    let server = Server::start();
    let mut c = Client::new(&server);

    assert_eq!(c.call(&[b"MULTI"]), ok());
    assert_eq!(c.call(&[b"CLIENT", b"HELP"]), queued());

    let Reply::Array(Some(results)) = c.call(&[b"EXEC"]) else {
        panic!("expected EXEC array");
    };

    assert_eq!(results.len(), 1);
    assert!(matches!(
        &results[0],
        Reply::Array(Some(entries)) if entries.len() == 10
    ));
}
