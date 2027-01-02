#![forbid(unsafe_code)]
// SPDX-License-Identifier: AGPL-3.0-only
#[path = "common/client.rs"]
#[allow(dead_code)]
mod client;
#[allow(dead_code)]
mod common;

use client::{Client, Reply};
use common::Server;

#[test]
fn info_server_reports_identity_bound_port_and_monotonic_uptime() {
    let server = Server::start();
    let mut client = Client::new(&server);
    let mut server_report = || {
        let Reply::Bulk(Some(report)) = client.call(&[b"INFO", b"SeRvEr"]) else {
            panic!("INFO server must return a bulk string");
        };
        String::from_utf8(report).unwrap()
    };

    let report = server_report();
    let fields = report.strip_prefix("# Server\r\n").unwrap();
    assert!(!fields.contains("\r\n# "));
    let fields: std::collections::HashMap<_, _> = fields
        .split("\r\n")
        .filter_map(|line| line.split_once(':'))
        .collect();
    assert_eq!(fields["reru_version"], env!("CARGO_PKG_VERSION"));
    assert!(!fields.contains_key("redis_version"));
    assert!(fields["process_id"].parse::<u32>().unwrap() > 0);
    assert_eq!(fields["tcp_port"].parse::<u16>().unwrap(), server.port);
    assert_eq!(fields["os"], std::env::consts::OS);
    assert_eq!(fields["arch_bits"].parse::<u32>().unwrap(), usize::BITS);
    assert_eq!(fields["redis_mode"], "standalone");
    let seconds = fields["uptime_in_seconds"].parse::<u64>().unwrap();
    assert_eq!(
        fields["uptime_in_days"].parse::<u64>().unwrap(),
        seconds / 86_400
    );
    let repeated = server_report();
    let next = repeated
        .lines()
        .find_map(|line| line.strip_prefix("uptime_in_seconds:"))
        .unwrap();
    assert!(next.parse::<u64>().unwrap() >= seconds);

    let alias_commands: [&[&[u8]]; 4] = [
        &[b"INFO"],
        &[b"INFO", b"all"],
        &[b"INFO", b"everything"],
        &[b"INFO", b"memory", b"server"],
    ];
    for args in alias_commands {
        let Reply::Bulk(Some(report)) = client.call(args) else {
            panic!("INFO must return a bulk string");
        };
        assert!(report.starts_with(b"# Server\r\n"));
        assert!(String::from_utf8(report).unwrap().contains("\r\n\r\n# "));
    }
    assert_eq!(
        client.call(&[b"INFO", b"unknown"]),
        Reply::Bulk(Some(Vec::new()))
    );
}
