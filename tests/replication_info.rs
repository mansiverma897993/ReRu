// SPDX-License-Identifier: AGPL-3.0-only
//! `ROLE` and `INFO replication`.
#[path = "common/client.rs"]
#[allow(dead_code)]
mod client;
#[allow(dead_code)]
mod common;

use client::{ok, Client, Reply};
use common::Server;
use std::io::{Read, Write};
use std::time::{Duration, Instant};

const WAIT: Duration = Duration::from_secs(5);

fn bulk(value: &str) -> Reply {
    Reply::Bulk(Some(value.as_bytes().to_vec()))
}

fn array(items: Vec<Reply>) -> Reply {
    Reply::Array(Some(items))
}

fn primary_role(replica_ports: &[u16]) -> Reply {
    let replicas = replica_ports
        .iter()
        .map(|port| array(vec![bulk("127.0.0.1"), bulk(&port.to_string()), bulk("0")]))
        .collect();
    array(vec![bulk("master"), Reply::Integer(0), array(replicas)])
}

fn replica_role(port: u16, state: &str, offset: i64) -> Reply {
    array(vec![
        bulk("slave"),
        bulk("127.0.0.1"),
        Reply::Integer(port.into()),
        bulk(state),
        Reply::Integer(offset),
    ])
}

fn text(reply: Reply) -> String {
    let Reply::Bulk(Some(bytes)) = reply else {
        panic!("expected a bulk reply, got {reply:?}")
    };
    String::from_utf8(bytes).unwrap()
}

fn replication(client: &mut Client) -> String {
    text(client.call(&[b"INFO", b"replication"]))
}

fn section(lines: &[&str]) -> String {
    let mut section = String::from("# Replication\r\n");
    for line in lines {
        section.push_str(line);
        section.push_str("\r\n");
    }
    section + "\r\n"
}

fn wait_for_info(client: &mut Client, expected: &str) {
    let deadline = Instant::now() + WAIT;
    loop {
        let report = replication(client);
        if report == expected {
            return;
        }
        assert!(Instant::now() < deadline, "still {report:?}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn follower(primary: &Server) -> Server {
    Server::start_with(&["--replicaof", "127.0.0.1", &primary.port.to_string()])
}

fn lone_primary() -> String {
    section(&["role:master", "connected_slaves:0"])
}

fn primary_with(ports: &[u16]) -> String {
    let mut lines = vec![
        "role:master".to_owned(),
        format!("connected_slaves:{}", ports.len()),
    ];
    for (index, port) in ports.iter().enumerate() {
        lines.push(format!(
            "slave{index}:ip=127.0.0.1,port={port},state=online"
        ));
    }
    section(&lines.iter().map(String::as_str).collect::<Vec<_>>())
}

fn following(port: u16, link: &str) -> String {
    section(&[
        "role:slave",
        "master_host:127.0.0.1",
        &format!("master_port:{port}"),
        &format!("master_link_status:{link}"),
        "connected_slaves:0",
    ])
}

#[test]
fn primary_without_replicas() {
    let server = Server::start();
    let mut client = Client::new(&server);
    assert_eq!(replication(&mut client), lone_primary());
    assert_eq!(client.call(&[b"ROLE"]), primary_role(&[]));
    assert_eq!(client.call(&[b"role"]), primary_role(&[]));
}

#[test]
fn primary_and_connected_replica_describe_each_other() {
    let primary = Server::start();
    let mut writer = Client::new(&primary);
    let replica = follower(&primary);
    let mut reader = Client::new(&replica);

    wait_for_info(&mut writer, &primary_with(&[replica.port]));
    wait_for_info(&mut reader, &following(primary.port, "up"));
    assert_eq!(writer.call(&[b"ROLE"]), primary_role(&[replica.port]));
    assert_eq!(
        reader.call(&[b"ROLE"]),
        replica_role(primary.port, "connected", 0)
    );
}

#[test]
fn a_disconnected_replica_leaves_the_list() {
    let primary = Server::start();
    let mut writer = Client::new(&primary);
    let first = follower(&primary);
    wait_for_info(&mut writer, &primary_with(&[first.port]));
    let second = follower(&primary);
    wait_for_info(&mut writer, &primary_with(&[first.port, second.port]));

    drop(first);
    wait_for_info(&mut writer, &primary_with(&[second.port]));
    assert_eq!(writer.call(&[b"ROLE"]), primary_role(&[second.port]));
    drop(second);
    wait_for_info(&mut writer, &lone_primary());
}

#[test]
fn a_replica_reports_a_stopped_primary_as_down() {
    let primary = Server::start();
    let port = primary.port;
    let replica = follower(&primary);
    let mut reader = Client::new(&replica);
    wait_for_info(&mut reader, &following(port, "up"));

    drop(primary);
    wait_for_info(&mut reader, &following(port, "down"));
    // Between retries the follower is either waiting or dialling again.
    let role = reader.call(&[b"ROLE"]);
    assert!(
        role == replica_role(port, "connect", -1) || role == replica_role(port, "connecting", -1),
        "{role:?}"
    );
}

#[test]
fn runtime_role_changes_update_both_sides() {
    let primary = Server::start();
    let mut writer = Client::new(&primary);
    let server = Server::start();
    let mut client = Client::new(&server);
    let port = primary.port.to_string();

    assert_eq!(
        client.call(&[b"REPLICAOF", b"127.0.0.1", port.as_bytes()]),
        ok()
    );
    wait_for_info(&mut client, &following(primary.port, "up"));
    wait_for_info(&mut writer, &primary_with(&[server.port]));

    assert_eq!(client.call(&[b"REPLICAOF", b"NO", b"ONE"]), ok());
    assert_eq!(replication(&mut client), lone_primary());
    wait_for_info(&mut writer, &lone_primary());
}

#[test]
fn a_bare_handshake_has_an_unknown_port_and_a_bad_one_is_refused() {
    let server = Server::start();
    let mut client = Client::new(&server);

    let mut tap = server.connect().unwrap();
    tap.write_all(b"*1\r\n$8\r\nREPLSYNC\r\n").unwrap();
    // The first byte of the full sync shows that the replica is registered.
    tap.read_exact(&mut [0; 1]).unwrap();
    wait_for_info(&mut client, &primary_with(&[0]));
    drop(tap);
    wait_for_info(&mut client, &lone_primary());

    assert_eq!(
        client.call(&[b"REPLSYNC", b"65536"]),
        Reply::Error(b"ERR Invalid replica port".to_vec())
    );
    assert_eq!(
        client.call(&[b"REPLSYNC", b"1", b"2"]),
        Reply::Error(b"ERR wrong number of arguments for 'replsync' command".to_vec())
    );
    assert_eq!(replication(&mut client), lone_primary());
}

#[test]
fn a_host_name_cannot_add_lines_to_the_report() {
    let server = Server::start();
    let mut client = Client::new(&server);
    assert_eq!(
        client.call(&[b"REPLICAOF", b"bad\r\nrole:master", b"1"]),
        ok()
    );
    let report = replication(&mut client);
    assert!(
        report.contains("master_host:bad??role:master\r\n"),
        "{report:?}"
    );
}

#[test]
fn role_checks_arity_and_works_in_transactions() {
    let server = Server::start();
    let mut client = Client::new(&server);
    let arity = Reply::Error(b"ERR wrong number of arguments for 'role' command".to_vec());
    assert_eq!(client.call(&[b"ROLE", b"extra"]), arity);

    assert_eq!(client.call(&[b"MULTI"]), ok());
    assert_eq!(client.call(&[b"ROLE"]), Reply::Simple(b"QUEUED".to_vec()));
    assert_eq!(client.call(&[b"EXEC"]), array(vec![primary_role(&[])]));
}

#[test]
fn the_default_report_includes_replication() {
    let server = Server::start();
    let mut client = Client::new(&server);
    for command in [&[b"INFO".as_slice()][..], &[b"INFO", b"all"]] {
        let report = text(client.call(command));
        assert!(report.contains(&lone_primary()), "{report:?}");
    }
    let report = text(client.call(&[b"INFO", b"server"]));
    assert!(!report.contains("# Replication"), "{report:?}");
}
