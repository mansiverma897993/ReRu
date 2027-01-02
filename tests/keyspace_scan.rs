#![forbid(unsafe_code)]
// SPDX-License-Identifier: AGPL-3.0-only
#[path = "common/client.rs"]
#[allow(dead_code)]
mod client;
#[allow(dead_code)]
mod common;

use client::{array, integer, ok, Client, Reply};
use common::Server;
use std::collections::HashSet;
use std::time::{SystemTime, UNIX_EPOCH};

fn bulk(value: &[u8]) -> Reply {
    Reply::Bulk(Some(value.to_vec()))
}

fn scan_page(reply: Reply) -> (Vec<u8>, Vec<Vec<u8>>) {
    let Reply::Array(Some(outer)) = reply else {
        panic!("SCAN must return an array");
    };
    let [Reply::Bulk(Some(cursor)), Reply::Array(Some(page))] = outer.as_slice() else {
        panic!("expected bulk cursor and array of keys: {outer:?}");
    };
    assert!(std::str::from_utf8(cursor).unwrap().parse::<u64>().is_ok());
    let keys = page
        .iter()
        .map(|key| match key {
            Reply::Bulk(Some(key)) => key.clone(),
            _ => panic!("expected a bulk key: {key:?}"),
        })
        .collect();
    (cursor.clone(), keys)
}

fn finish_scan(
    client: &mut Client,
    mut cursor: Vec<u8>,
    found: &mut HashSet<Vec<u8>>,
    count: &[u8],
    limit: usize,
) {
    for _ in 0..limit {
        if cursor == b"0" {
            return;
        }
        let (next, page) = scan_page(client.call(&[b"SCAN", &cursor, b"COUNT", count]));
        found.extend(page);
        cursor = next;
    }
    assert_eq!(cursor, b"0", "SCAN did not finish");
}

#[test]
fn keys_and_scan_filter_live_keys_by_glob_and_type() {
    let server = Server::start();
    let mut client = Client::new(&server);
    assert_eq!(client.call(&[b"SET", b"user:a", b"1"]), ok());
    assert_eq!(client.call(&[b"SET", b"user:b", b"2"]), ok());
    assert_eq!(
        client.call(&[b"HSET", b"user:h", b"field", b"value"]),
        integer(1)
    );
    assert_eq!(client.call(&[b"SET", b"other", b"x", b"PX", b"1"]), ok());
    std::thread::sleep(std::time::Duration::from_millis(5));
    assert_eq!(
        client.call(&[b"KEYS", b"user:*"]),
        array(vec![bulk(b"user:a"), bulk(b"user:b"), bulk(b"user:h")])
    );
    assert_eq!(client.call(&[b"KEYS", b"USER:*"]), array(vec![]));
    assert_eq!(
        client.call(&[b"KEYS", b"*"]),
        array(vec![bulk(b"user:a"), bulk(b"user:b"), bulk(b"user:h")])
    );
    let mut cursor = b"0".to_vec();
    let mut found = Vec::new();
    for _ in 0..10 {
        let response = client.call(&[
            b"SCAN", &cursor, b"COUNT", b"1", b"MATCH", b"user:*", b"TYPE", b"string",
        ]);
        let (next, page) = scan_page(response);
        found.extend(page);
        cursor = next;
        if cursor == b"0" {
            break;
        }
    }
    assert_eq!(cursor, b"0");
    found.sort_unstable();
    assert_eq!(found, [b"user:a".to_vec(), b"user:b".to_vec()]);
    assert!(matches!(
        client.call(&[b"RANDOMKEY"]),
        Reply::Bulk(Some(key)) if [b"user:a".as_slice(), b"user:b", b"user:h"].contains(&key.as_slice())
    ));
}

#[test]
fn independent_scans_cover_stable_binary_keys_during_deletes_and_growth() {
    let server = Server::start();
    let mut writer = Client::new(&server);
    let mut first = Client::new(&server);
    let mut second = Client::new(&server);
    assert_eq!(writer.call(&[b"SET", b"a-removed", b"v"]), ok());
    let stable = [b"b\0".as_slice(), b"c\xff", b"d\r\n", b"e"];
    for key in stable {
        assert_eq!(writer.call(&[b"SET", key, b"v"]), ok());
    }
    let (first_cursor, first_page) = scan_page(first.call(&[b"SCAN", b"0", b"COUNT", b"1"]));
    let (second_cursor, second_page) = scan_page(second.call(&[b"SCAN", b"0", b"COUNT", b"2"]));
    assert_ne!(first_cursor, b"0");
    assert_ne!(second_cursor, b"0");
    assert_eq!(writer.call(&[b"DEL", b"a-removed"]), integer(1));

    // Insert enough unrelated keys to grow the backing hash map between pages.
    let mut args = vec![b"MSET".to_vec()];
    for n in 0..256 {
        args.push(format!("new:{n:04}").into_bytes());
        args.push(b"v".to_vec());
    }
    assert_eq!(writer.call_many(&args), ok());

    let mut one = first_page.into_iter().collect();
    let mut two = second_page.into_iter().collect();
    finish_scan(&mut first, first_cursor, &mut one, b"1", 300);
    finish_scan(&mut second, second_cursor, &mut two, b"3", 100);
    for key in stable {
        assert!(one.contains(key), "first cursor lost {key:?}");
        assert!(two.contains(key), "second cursor lost {key:?}");
    }
}

#[test]
fn scan_cursors_survive_a_rolled_back_write() {
    let server = Server::start_with(&["--maxmemory", "512", "--maxmemory-policy", "noeviction"]);
    let mut writer = Client::new(&server);
    let mut reader = Client::new(&server);
    let keys = [b"keep:a\0".as_slice(), b"keep:b\xff", b"keep:c", b"keep:d"];
    for key in keys {
        assert_eq!(writer.call(&[b"SET", key, b"v"]), ok());
    }
    let (cursor, first) = scan_page(reader.call(&[b"SCAN", b"0", b"COUNT", b"1"]));
    assert_ne!(cursor, b"0");
    let oversized = [b'x'; 1024];
    assert_eq!(
        writer.call(&[b"MSET", keys[0], b"changed", b"rejected", &oversized]),
        Reply::Error(b"OOM command not allowed when used memory > 'maxmemory'.".to_vec())
    );
    assert_eq!(writer.call(&[b"GET", keys[0]]), bulk(b"v"));
    assert_eq!(writer.call(&[b"GET", b"rejected"]), Reply::Bulk(None));

    let mut seen = first.into_iter().collect();
    finish_scan(&mut reader, cursor, &mut seen, b"1", keys.len());
    assert_eq!(seen, keys.into_iter().map(<[u8]>::to_vec).collect());
}

#[test]
fn scan_progresses_through_empty_pages_and_caps_large_count_hints() {
    let server = Server::start();
    let mut client = Client::new(&server);
    let empty = array(vec![bulk(b"0"), array(vec![])]);
    assert_eq!(client.call(&[b"SCAN", b"0"]), empty);
    assert_eq!(
        client.call(&[b"SCAN", b"18446744073709551616"]),
        Reply::Error(b"ERR invalid cursor".to_vec())
    );
    assert_eq!(
        client.call(&[b"SCAN", b"0", b"COUNT", b"0"]),
        Reply::Error(b"ERR syntax error".to_vec())
    );
    let mut args = vec![b"MSET".to_vec()];
    for n in 0..5000 {
        args.push(format!("key:{n}").into_bytes());
        args.push(b"v".to_vec());
    }
    assert_eq!(client.call_many(&args), ok());
    let (next, keys) =
        scan_page(client.call(&[b"SCAN", b"0", b"MATCH", b"absent*", b"COUNT", b"1"]));
    assert_ne!(next, b"0");
    assert!(keys.is_empty());
    let (next, keys) = scan_page(client.call(&[b"SCAN", b"0", b"COUNT", b"1000000"]));
    assert_ne!(next, b"0");
    assert_eq!(keys.len(), 4096);
    let mut all = keys.into_iter().collect();
    finish_scan(&mut client, next, &mut all, b"1000", 2);
    assert_eq!(all.len(), 5000);
}

#[test]
fn scan_observes_key_membership_changes_within_exec() {
    let server = Server::start();
    let mut client = Client::new(&server);
    assert_eq!(client.call(&[b"SET", b"before", b"v"]), ok());
    assert_eq!(client.call(&[b"MULTI"]), ok());
    let queued = Reply::Simple(b"QUEUED".to_vec());
    assert_eq!(client.call(&[b"RENAME", b"before", b"after\0"]), queued);
    assert_eq!(client.call(&[b"SCAN", b"0"]), queued);
    assert_eq!(client.call(&[b"FLUSHDB"]), queued);
    assert_eq!(client.call(&[b"SCAN", b"0"]), queued);
    assert_eq!(
        client.call(&[b"EXEC"]),
        array(vec![
            ok(),
            array(vec![bulk(b"0"), array(vec![bulk(b"after\0")])]),
            ok(),
            array(vec![bulk(b"0"), array(vec![])]),
        ])
    );
}

#[test]
fn randomkey_and_expiretime_handle_missing_and_absolute_deadlines() {
    let server = Server::start();
    let mut client = Client::new(&server);
    assert_eq!(client.call(&[b"RANDOMKEY"]), Reply::Bulk(None));
    assert_eq!(client.call(&[b"EXPIRETIME", b"missing"]), integer(-2));
    assert_eq!(client.call(&[b"SET", b"only", b"value"]), ok());
    assert_eq!(client.call(&[b"RANDOMKEY"]), bulk(b"only"));
    assert_eq!(client.call(&[b"PEXPIRETIME", b"only"]), integer(-1));
    let future = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
        + 60000;
    assert_eq!(
        client.call(&[b"PEXPIREAT", b"only", future.to_string().as_bytes()]),
        integer(1)
    );
    assert!(
        matches!(client.call(&[b"PEXPIRETIME", b"only"]), Reply::Integer(value) if (future - value).abs() <= 2)
    );
    assert!(
        matches!(client.call(&[b"EXPIRETIME", b"only"]), Reply::Integer(value) if (future / 1000 - value).abs() <= 1)
    );
}

#[test]
fn expiretime_rounds_the_absolute_second_half_up() {
    let server = Server::start();
    let mut client = Client::new(&server);
    let base = (SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
        / 1000
        + 200)
        * 1000;
    for offset in [0i64, 1, 300, 499, 500, 501, 700, 999, 1000] {
        let deadline = base + offset;
        assert_eq!(client.call(&[b"SET", b"k", b"v"]), ok());
        assert_eq!(
            client.call(&[b"PEXPIREAT", b"k", deadline.to_string().as_bytes()]),
            integer(1)
        );
        // Absolute deadlines are stored exactly, so both replies are exact.
        // The restart test in cache_lifecycle.rs is the regression guard: the
        // old code's drift was usually hidden by integer truncation here.
        assert_eq!(
            client.call(&[b"PEXPIRETIME", b"k"]),
            integer(deadline),
            "{offset}"
        );
        assert_eq!(
            client.call(&[b"EXPIRETIME", b"k"]),
            integer(deadline / 1000 + i64::from(offset % 1000 >= 500)),
            "{offset}"
        );
    }
}

#[test]
fn absolute_set_and_getex_expiry_round_expiretime() {
    let server = Server::start();
    let mut client = Client::new(&server);
    let base = (SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
        / 1000
        + 200)
        * 1000;
    for offset in [300i64, 499, 500, 501, 700, 999] {
        let deadline = base + offset;
        let text = deadline.to_string();
        assert_eq!(
            client.call(&[b"SET", b"k", b"v", b"PXAT", text.as_bytes()]),
            ok()
        );
        assert_eq!(client.call(&[b"PEXPIRETIME", b"k"]), integer(deadline));
        assert_eq!(
            client.call(&[b"EXPIRETIME", b"k"]),
            integer(base / 1000 + i64::from(offset >= 500)),
            "{offset}"
        );

        assert_eq!(
            client.call(&[b"GETEX", b"k", b"PXAT", text.as_bytes()]),
            bulk(b"v")
        );
        assert_eq!(client.call(&[b"PEXPIRETIME", b"k"]), integer(deadline));
        assert_eq!(
            client.call(&[b"EXPIRETIME", b"k"]),
            integer(base / 1000 + i64::from(offset >= 500)),
            "{offset}"
        );
    }
}
