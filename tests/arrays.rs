#![forbid(unsafe_code)]
// SPDX-License-Identifier: AGPL-3.0-only
#[path = "common/client.rs"]
#[allow(dead_code)]
mod client;
#[allow(dead_code)]
mod common;

use client::{array, integer, ok, queued, Client, Reply};
use common::Server;

#[test]
fn array_info_reports_exact_sparse_metadata() {
    let server = Server::start();
    let mut c = Client::new(&server);
    assert_eq!(
        c.call(&[b"ARMSET", b"info-array", b"3", b"x", b"7", b"y"]),
        integer(2)
    );
    assert_eq!(c.call(&[b"ARSEEK", b"info-array", b"8"]), integer(1));
    assert_eq!(
        c.call(&[b"ARINFO", b"info-array"]),
        array(vec![
            bulk(b"count"),
            integer(2),
            bulk(b"len"),
            integer(8),
            bulk(b"next-insert-index"),
            integer(8),
            bulk(b"slices"),
            integer(2),
            bulk(b"directory-size"),
            integer(2),
            bulk(b"super-dir-entries"),
            integer(0),
            bulk(b"slice-size"),
            integer(1),
        ])
    );
}

#[test]
fn array_numeric_rounding_and_text_length_match_redis() {
    let server = Server::start();
    let mut c = Client::new(&server);
    let half = "1.0000000000000000000542101086242752217003726400434970855712890625";
    let above = format!("{half}{}1", "0".repeat(1000));
    let hex_above = format!("0x1.0000000000000001{}1", "0".repeat(1000));
    let accepted = format!("1.{}", "0".repeat(5117));
    let rejected = format!("1.{}", "0".repeat(5118));
    let mut reference = std::env::var("RERU_REDIS_REFERENCE_PORT")
        .ok()
        .map(|port| Client::on_port(port.parse().unwrap()));
    for (value, expected) in [
        (half, b"0".as_slice()),
        (above.as_str(), b"1.0842021724855044e-19".as_slice()),
        (hex_above.as_str(), b"1.0842021724855044e-19".as_slice()),
        (accepted.as_str(), b"0".as_slice()),
        (rejected.as_str(), b"-1".as_slice()),
    ] {
        c.call(&[b"DEL", b"rounded"]);
        assert_eq!(
            c.call(&[b"ARSET", b"rounded", b"0", value.as_bytes(), b"-1"]),
            integer(2)
        );
        let actual = c.call(&[b"AROP", b"rounded", b"0", b"1", b"SUM"]);
        assert_eq!(actual, bulk(expected));
        if let Some(reference) = &mut reference {
            reference.call(&[b"DEL", b"rounded-reference"]);
            reference.call(&[
                b"ARSET",
                b"rounded-reference",
                b"0",
                value.as_bytes(),
                b"-1",
            ]);
            assert_eq!(
                actual,
                reference.call(&[b"AROP", b"rounded-reference", b"0", b"1", b"SUM"])
            );
        }
    }
    if let Some(reference) = &mut reference {
        reference.call(&[b"DEL", b"rounded-reference"]);
    }
}

#[test]
fn array_aggregates_preserve_decimal_and_large_integer_precision() {
    let server = Server::start();
    let mut c = Client::new(&server);
    assert_eq!(
        c.call(&[
            b"ARSET",
            b"numbers",
            b"0",
            b"9223372036854775807",
            b"-9223372036854775808"
        ]),
        integer(2)
    );
    assert_eq!(
        c.call(&[b"AROP", b"numbers", b"0", b"1", b"SUM"]),
        bulk(b"-1")
    );
    assert_eq!(
        c.call(&[b"ARSET", b"numbers", b"0", b"0.1", b"0.2"]),
        integer(0)
    );
    assert_eq!(
        c.call(&[b"AROP", b"numbers", b"0", b"1", b"SUM"]),
        bulk(b"0.3")
    );
    assert_eq!(c.call(&[b"ARSET", b"numbers", b"0", b"1e400"]), integer(0));
    assert_eq!(
        c.call(&[b"AROP", b"numbers", b"0", b"0", b"SUM"]),
        bulk(b"1e+400")
    );
}

#[test]
fn array_numeric_aggregates_match_redis_reference() {
    let Ok(port) = std::env::var("RERU_REDIS_REFERENCE_PORT") else {
        return;
    };
    let server = Server::start();
    let mut c = Client::new(&server);
    let mut reference = Client::on_port(port.parse().unwrap());
    for values in [
        vec![b"-0".as_slice()],
        vec![b"0".as_slice(), b"-0"],
        vec![b"-0".as_slice(), b"0"],
        vec![b"-0".as_slice(), b"-0"],
        vec![b"0.1".as_slice(), b"0.2", b"0.3", b"-0.6"],
        vec![b"9223372036854775807".as_slice(), b"-9223372036854775808"],
        vec![b"9007199254740993".as_slice(), b"-9007199254740992", b"1.5"],
        vec![
            b"9223372036854775807".as_slice(),
            b"-9223372036854775808",
            b"1.5",
            b"nan",
            b"inf",
            b"1e400",
            b" 2",
            b"2x",
            b"0x10",
        ],
        vec![
            b"0x1.8p2".as_slice(),
            b"-0x1p-4",
            b"0x1.fffffffffffffffep63",
        ],
        vec![
            b"1e-4932".as_slice(),
            b"1e-4940",
            b"1e4932",
            b"1e4933",
            b"1e-9999",
        ],
        vec![b"inf".as_slice(), b"-inf", b"0"],
        vec![b"1.0000000000000000000542101086242752217003726400434970855712890625".as_slice()],
    ] {
        c.call(&[b"DEL", b"numeric-array"]);
        reference.call(&[b"DEL", b"numeric-array"]);
        let mut args = vec![b"ARSET".as_slice(), b"numeric-array", b"0"];
        args.extend(values);
        assert_eq!(c.call(&args), reference.call(&args));
        for op in [b"SUM".as_slice(), b"MIN", b"MAX", b"AND", b"OR", b"XOR"] {
            for (start, end) in [
                (b"0".as_slice(), b"10".as_slice()),
                (b"10".as_slice(), b"0".as_slice()),
            ] {
                let query = [b"AROP".as_slice(), b"numeric-array", start, end, op];
                assert_eq!(c.call(&query), reference.call(&query), "{args:?} {query:?}");
            }
        }
    }
    reference.call(&[b"DEL", b"numeric-array"]);
}

#[test]
fn array_rdb_save_failures_leave_the_server_usable() {
    let directory = common::temp_path("reru-array-rdb", "");
    std::fs::create_dir(&directory).unwrap();
    {
        let server = Server::start_with(&[
            "--dir",
            directory.to_str().unwrap(),
            "--dbfilename",
            "arrays.rdb",
        ]);
        let mut c = Client::new(&server);
        assert_eq!(c.call(&[b"ARSET", b"a", b"0", b"value"]), integer(1));
        for name in [b"SAVE".as_slice(), b"BGSAVE"] {
            assert_eq!(
                c.call(&[name]),
                Reply::Error(b"ERR RDB arrays are not supported yet".to_vec())
            );
        }
        assert_eq!(c.call(&[b"ARGET", b"a", b"0"]), bulk(b"value"));
        assert_eq!(c.call(&[b"DEL", b"a"]), integer(1));
        assert_eq!(c.call(&[b"SAVE"]), ok());
    }
    std::fs::remove_file(directory.join("arrays.rdb")).unwrap();
    std::fs::remove_dir(directory).unwrap();
}

#[test]
fn array_error_replies_match_redis_reference() {
    let Ok(port) = std::env::var("RERU_REDIS_REFERENCE_PORT") else {
        return;
    };
    let server = Server::start();
    let mut c = Client::new(&server);
    let mut reference = Client::on_port(port.parse().unwrap());
    reference.call(&[b"DEL", b"errors-array"]);
    for line in [
        "ARSET errors-array 0 1 2 text",
        "ARSET errors-array -1 x",
        "ARSET errors-array 18446744073709551615 x",
        "ARSET errors-array 18446744073709551614 x y",
        "ARMSET errors-array 0 x 1",
        "ARMSET errors-array 0 x bad y",
        "ARGET errors-array bad",
        "ARMGET errors-array 0 bad",
        "ARDEL errors-array 0 bad",
        "ARDELRANGE errors-array 0 1 2",
        "ARDELRANGE errors-array 0 bad",
        "ARGETRANGE errors-array 0 1000000",
        "ARSCAN errors-array 0 3 LIMIT 0",
        "ARSCAN errors-array 0 3 LIMIT x",
        "ARSCAN errors-array 0 3 FOO 1",
        "ARSCAN errors-array 0 3 LIMIT 1 extra",
        "ARSEEK errors-array -1",
        "ARRING errors-array 0 x",
        "ARRING errors-array -1 x",
        "ARLASTITEMS errors-array bad",
        "ARLASTITEMS errors-array 5 FOO",
        "AROP errors-array 0 3 FOO",
        "AROP errors-array 0 3 SUM extra",
        "AROP errors-array 0 3 MATCH",
        "AROP errors-array 0 3 AND",
        "ARGREP errors-array 0 3 UNKNOWN x",
        "ARGREP errors-array 0 3 MATCH 1 LIMIT 0",
        "ARGREP errors-array 0 3 MATCH 1 AND OR EXACT text",
        "ARINFO errors-array bad",
    ] {
        let args: Vec<&[u8]> = line.split_ascii_whitespace().map(str::as_bytes).collect();
        assert_eq!(c.call(&args), reference.call(&args), "{line}");
    }
    reference.call(&[b"DEL", b"errors-array"]);
}

#[test]
fn array_state_transitions_match_redis_reference() {
    let Ok(port) = std::env::var("RERU_REDIS_REFERENCE_PORT") else {
        return;
    };
    let server = Server::start();
    let mut c = Client::new(&server);
    let mut reference = Client::on_port(port.parse().unwrap());
    reference.call(&[b"DEL", b"random-array"]);
    let mut seed = 204u64;
    for step in 0..120 {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
        let index = ((seed >> 32) % 16).to_string().into_bytes();
        let value = (step % 13).to_string().into_bytes();
        let size = ((seed >> 40) % 15 + 1).to_string().into_bytes();
        let args: Vec<&[u8]> = match seed % 7 {
            0 => vec![b"ARSET", b"random-array", &index, &value],
            1 => vec![b"ARINSERT", b"random-array", &value, b"1.5"],
            2 => vec![b"ARRING", b"random-array", &size, &value, b"2"],
            3 => vec![b"ARDEL", b"random-array", &index],
            4 => vec![b"ARSEEK", b"random-array", &index],
            5 => vec![b"ARDELRANGE", b"random-array", &index, b"3"],
            _ => vec![b"ARMSET", b"random-array", &index, &value, b"9", b"text"],
        };
        let before = c.call(&[b"ARSCAN", b"random-array", b"0", b"64"]);
        let next = c.call(&[b"ARNEXT", b"random-array"]);
        assert_eq!(
            c.call(&args),
            reference.call(&args),
            "step {step}, {args:?}, before {before:?} next {next:?}"
        );
        for query in [
            vec![b"ARLEN".as_slice(), b"random-array"],
            vec![b"ARCOUNT".as_slice(), b"random-array"],
            vec![b"ARNEXT".as_slice(), b"random-array"],
            vec![b"ARSCAN".as_slice(), b"random-array", b"64", b"0"],
            vec![b"ARLASTITEMS".as_slice(), b"random-array", b"5"],
            vec![b"AROP".as_slice(), b"random-array", b"0", b"64", b"SUM"],
            vec![b"AROP".as_slice(), b"random-array", b"0", b"64", b"OR"],
        ] {
            assert_eq!(
                c.call(&query),
                reference.call(&query),
                "step {step}, {query:?}"
            );
        }
    }
    reference.call(&[b"DEL", b"random-array"]);
}

#[test]
fn arrays_survive_snapshot_aof_rewrite_and_cursor_exhaustion() {
    for mode in ["--snapshot", "--appendonly"] {
        let path = common::temp_path(
            "reru-arrays",
            if mode == "--snapshot" {
                ".snap"
            } else {
                ".aof"
            },
        );
        {
            let server = Server::start_with(&[mode, path.to_str().unwrap()]);
            let mut c = Client::new(&server);
            assert_eq!(
                c.call(&[b"ARMSET", b"a", b"0", b"zero\0", b"4294967296", b"far"]),
                integer(2)
            );
            assert_eq!(
                c.call(&[b"ARSEEK", b"a", b"18446744073709551615"]),
                integer(1)
            );
            assert_eq!(c.call(&[b"PEXPIRE", b"a", b"60000"]), integer(1));
            assert_eq!(c.call(&[b"COPY", b"a", b"copy"]), integer(1));
            assert_eq!(c.call(&[b"RENAME", b"copy", b"renamed"]), ok());
            if mode == "--appendonly" {
                assert_eq!(
                    c.call(&[b"BGREWRITEAOF"]),
                    Reply::Simple(b"Background append only file rewriting started".to_vec())
                );
                let end = std::time::Instant::now() + std::time::Duration::from_secs(5);
                loop {
                    let Reply::Bulk(Some(info)) = c.call(&[b"INFO", b"persistence"]) else {
                        panic!("expected persistence info");
                    };
                    let info = String::from_utf8(info).unwrap();
                    if info.contains("aof_rewrites:1\r\n") {
                        assert!(info.contains("aof_last_bgrewrite_status:ok\r\n"));
                        break;
                    }
                    assert!(std::time::Instant::now() < end, "rewrite timed out");
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
            }
        }
        {
            let server = Server::start_with(&[mode, path.to_str().unwrap()]);
            let mut c = Client::new(&server);
            for key in [b"a".as_slice(), b"renamed"] {
                assert_eq!(c.call(&[b"TYPE", key]), Reply::Simple(b"array".to_vec()));
                assert_eq!(
                    c.call(&[b"ARMGET", key, b"0", b"1", b"4294967296"]),
                    array(vec![bulk(b"zero\0"), Reply::Bulk(None), bulk(b"far")])
                );
                assert_eq!(c.call(&[b"ARNEXT", key]), Reply::Bulk(None));
                assert!(
                    matches!(c.call(&[b"PTTL",key]),Reply::Integer(value) if value>0 && value<=60000)
                );
            }
        }
        std::fs::remove_file(path).unwrap();
    }
}

#[test]
fn arrays_replicate_initial_state_and_cursor_updates() {
    let primary = Server::start();
    let mut writer = Client::new(&primary);
    assert_eq!(writer.call(&[b"ARINSERT", b"a", b"one"]), integer(0));
    let replica = Server::start_with(&["--replicaof", "127.0.0.1", &primary.port.to_string()]);
    let mut reader = Client::new(&replica);
    let end = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while reader.call(&[b"ARGET", b"a", b"0"]) != bulk(b"one") {
        assert!(std::time::Instant::now() < end);
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert_eq!(writer.call(&[b"ARSEEK", b"a", b"4294967296"]), integer(1));
    assert_eq!(
        writer.call(&[b"ARINSERT", b"a", b"two\0"]),
        integer(4294967296)
    );
    while reader.call(&[b"ARNEXT", b"a"]) != integer(4294967297) {
        assert!(std::time::Instant::now() < end);
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert_eq!(
        reader.call(&[b"ARGET", b"a", b"4294967296"]),
        bulk(b"two\0")
    );
    assert_eq!(
        reader.call(&[b"ARINSERT", b"a", b"rejected"]),
        Reply::Error(b"READONLY You can't write against a read only replica.".to_vec())
    );
}

#[test]
fn arrays_reject_unsupported_rdb_and_options_explicitly() {
    let server = Server::start();
    let mut c = Client::new(&server);
    assert_eq!(c.call(&[b"ARSET", b"a", b"0", b"value"]), integer(1));
    assert_eq!(
        c.call(&[b"DUMP", b"a"]),
        Reply::Error(b"ERR RDB arrays are not supported yet".to_vec())
    );
    assert_eq!(
        c.call(&[b"ARINFO", b"a", b"FULL"]),
        Reply::Error(b"ERR ARINFO FULL is not supported by ReRu".to_vec())
    );
    assert_eq!(
        c.call(&[b"ARGREP", b"a", b"0", b"2", b"RE", b".*"]),
        Reply::Error(b"ERR ARGREP RE is not supported by ReRu".to_vec())
    );
    assert_eq!(
        c.call(&[b"ARGETRANGE", b"a", b"0", b"1000000"]),
        Reply::Error(b"ERR range exceeds maximum of 1000000 items".to_vec())
    );
}

fn bulk(value: &[u8]) -> Reply {
    Reply::Bulk(Some(value.to_vec()))
}

#[test]
fn sparse_array_core_binary_bounds_and_atomic_errors() {
    let server = Server::start();
    let mut c = Client::new(&server);
    assert_eq!(
        c.call(&[b"ARSET", b"a\0", b"4294967296", b"x\0"]),
        integer(1)
    );
    assert_eq!(c.call(&[b"TYPE", b"a\0"]), Reply::Simple(b"array".to_vec()));
    assert_eq!(c.call(&[b"ARLEN", b"a\0"]), integer(4294967297));
    assert_eq!(c.call(&[b"ARCOUNT", b"a\0"]), integer(1));
    assert_eq!(c.call(&[b"ARNEXT", b"a\0"]), integer(0));
    assert_eq!(c.call(&[b"ARGET", b"a\0", b"0"]), Reply::Bulk(None));
    assert_eq!(
        c.call(&[b"ARMGET", b"a\0", b"4294967296", b"1"]),
        array(vec![bulk(b"x\0"), Reply::Bulk(None)])
    );
    assert_eq!(
        c.call(&[b"ARMSET", b"a\0", b"2", b"two", b"bad", b"bad"]),
        Reply::Error(b"ERR invalid array index".to_vec())
    );
    assert_eq!(c.call(&[b"ARGET", b"a\0", b"2"]), Reply::Bulk(None));
    assert_eq!(
        c.call(&[
            b"ARSET",
            b"a\0",
            b"18446744073709551614",
            b"last",
            b"overflow"
        ]),
        Reply::Error(b"ERR array index overflow".to_vec())
    );
    assert_eq!(
        c.call(&[b"ARSET", b"a\0", b"18446744073709551614", b"last"]),
        integer(1)
    );
    assert_eq!(c.call(&[b"ARLEN", b"a\0"]), bulk(b"18446744073709551615"));
    assert_eq!(
        c.call(&[b"ARSEEK", b"a\0", b"18446744073709551615"]),
        integer(1)
    );
    assert_eq!(c.call(&[b"ARNEXT", b"a\0"]), Reply::Bulk(None));
    assert_eq!(
        c.call(&[b"ARINSERT", b"a\0", b"blocked"]),
        Reply::Error(b"ERR insert index overflow".to_vec())
    );
    assert_eq!(
        c.call(&[b"ARDEL", b"a\0", b"4294967296", b"18446744073709551614"]),
        integer(2)
    );
    assert_eq!(c.call(&[b"EXISTS", b"a\0"]), integer(0));
}

#[test]
fn array_ranges_ring_cursor_and_aggregates() {
    let server = Server::start();
    let mut c = Client::new(&server);
    assert_eq!(c.call(&[b"ARINSERT", b"a", b"A", b"B", b"C"]), integer(2));
    assert_eq!(c.call(&[b"ARSEEK", b"a", b"2"]), integer(1));
    assert_eq!(c.call(&[b"ARRING", b"a", b"5", b"D"]), integer(3));
    assert_eq!(
        c.call(&[b"ARGETRANGE", b"a", b"3", b"0"]),
        array(vec![bulk(b"D"), bulk(b"B"), bulk(b"A"), bulk(b"C")])
    );
    assert_eq!(c.call(&[b"ARRING", b"a", b"2", b"E"]), integer(0));
    assert_eq!(
        c.call(&[b"ARLASTITEMS", b"a", b"10"]),
        array(vec![bulk(b"D"), bulk(b"E")])
    );
    assert_eq!(
        c.call(&[b"ARSCAN", b"a", b"2", b"0", b"LIMIT", b"1"]),
        array(vec![array(vec![integer(1), bulk(b"D")])])
    );
    assert_eq!(c.call(&[b"ARDELRANGE", b"a", b"1", b"0"]), integer(2));
    assert_eq!(
        c.call(&[b"ARSET", b"a", b"0", b"1", b"2", b"text", b"4", b"1.5"]),
        integer(5)
    );
    assert_eq!(c.call(&[b"AROP", b"a", b"0", b"10", b"SUM"]), bulk(b"8.5"));
    assert_eq!(c.call(&[b"AROP", b"a", b"0", b"10", b"USED"]), integer(5));
    assert_eq!(c.call(&[b"AROP", b"a", b"0", b"10", b"XOR"]), integer(6));
    assert_eq!(
        c.call(&[b"ARGREP", b"a", b"0", b"10", b"GLOB", b"*e*", b"WITHVALUES"]),
        array(vec![array(vec![integer(2), bulk(b"text")])])
    );
}

#[test]
fn every_array_command_rejects_wrong_types_and_wrong_arity() {
    let server = Server::start();
    let mut c = Client::new(&server);
    assert_eq!(c.call(&[b"SET", b"wrong", b"value"]), ok());
    for args in command_examples() {
        let mut wrong = args.clone();
        wrong[1] = b"wrong";
        assert_eq!(
            c.call(&wrong),
            Reply::Error(
                b"WRONGTYPE Operation against a key holding the wrong kind of value".to_vec()
            ),
            "{wrong:?}"
        );
        let short = [args[0]];
        let name = String::from_utf8_lossy(args[0]).to_ascii_lowercase();
        assert_eq!(
            c.call(&short),
            Reply::Error(
                format!("ERR wrong number of arguments for '{name}' command").into_bytes()
            )
        );
    }
}

fn command_examples() -> Vec<Vec<&'static [u8]>> {
    vec![
        vec![b"ARSET", b"test-array", b"0", b"A"],
        vec![b"ARMSET", b"test-array", b"2", b"B"],
        vec![b"ARGET", b"test-array", b"0"],
        vec![b"ARMGET", b"test-array", b"0", b"1"],
        vec![b"ARLEN", b"test-array"],
        vec![b"ARCOUNT", b"test-array"],
        vec![b"ARNEXT", b"test-array"],
        vec![b"ARSEEK", b"test-array", b"2"],
        vec![b"ARINSERT", b"test-array", b"C"],
        vec![b"ARRING", b"test-array", b"5", b"D"],
        vec![b"ARGETRANGE", b"test-array", b"0", b"5"],
        vec![b"ARSCAN", b"test-array", b"5", b"0"],
        vec![b"ARLASTITEMS", b"test-array", b"5"],
        vec![b"ARGREP", b"test-array", b"0", b"10", b"MATCH", b"A"],
        vec![b"AROP", b"test-array", b"0", b"10", b"USED"],
        vec![b"ARINFO", b"test-array"],
        vec![b"ARDEL", b"test-array", b"1"],
        vec![b"ARDELRANGE", b"test-array", b"0", b"10"],
    ]
}

#[test]
fn arrays_match_redis_reference() {
    let Ok(port) = std::env::var("RERU_REDIS_REFERENCE_PORT") else {
        return;
    };
    let server = Server::start();
    let mut c = Client::new(&server);
    let mut reference = Client::on_port(port.parse().unwrap());
    reference.call(&[b"DEL", b"test-array"]);
    for args in command_examples() {
        let actual = c.call(&args);
        let expected = reference.call(&args);
        if args[0] == b"ARINFO" {
            let (Reply::Array(Some(actual)), Reply::Array(Some(expected))) = (actual, expected)
            else {
                panic!("expected array metadata");
            };
            assert_eq!(&actual[..6], &expected[..6]);
        } else {
            assert_eq!(actual, expected, "{args:?}");
        }
    }
    reference.call(&[b"ARSET", b"test-array", b"0", b"fixture"]);
    let Reply::Bulk(Some(payload)) = reference.call(&[b"DUMP", b"test-array"]) else {
        panic!("expected array DUMP");
    };
    assert_eq!(
        c.call(&[b"RESTORE", b"unsupported-array", b"0", &payload]),
        Reply::Error(b"ERR RDB arrays are not supported yet".to_vec())
    );
    assert_eq!(c.call(&[b"EXISTS", b"unsupported-array"]), integer(0));
    reference.call(&[b"DEL", b"test-array"]);
}

#[test]
fn arrays_watch_ttl_noeviction_and_transactions() {
    let server = Server::start();
    let mut c = Client::new(&server);
    let mut watch = Client::new(&server);
    assert_eq!(c.call(&[b"ARINSERT", b"a", b"first"]), integer(0));
    assert_eq!(c.call(&[b"PEXPIRE", b"a", b"60000"]), integer(1));
    let deadline = c.call(&[b"PEXPIRETIME", b"a"]);
    assert_eq!(watch.call(&[b"WATCH", b"a"]), ok());
    assert_eq!(c.call(&[b"MULTI"]), ok());
    assert_eq!(c.call(&[b"ARINSERT", b"a", b"second"]), queued());
    assert_eq!(c.call(&[b"EXEC"]), array(vec![integer(1)]));
    assert_eq!(watch.call(&[b"MULTI"]), ok());
    assert_eq!(watch.call(&[b"EXEC"]), Reply::Array(None));
    assert_eq!(c.call(&[b"PEXPIRETIME", b"a"]), deadline);
    assert_eq!(c.call(&[b"CONFIG", b"SET", b"maxmemory", b"1"]), ok());
    assert_eq!(
        c.call(&[b"ARINSERT", b"a", b"rejected"]),
        Reply::Error(b"OOM command not allowed when used memory > 'maxmemory'.".to_vec())
    );
    assert_eq!(c.call(&[b"ARNEXT", b"a"]), integer(2));
    assert_eq!(c.call(&[b"ARCOUNT", b"a"]), integer(2));
}
