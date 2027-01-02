#![forbid(unsafe_code)]
// SPDX-License-Identifier: AGPL-3.0-only
#[path = "common/client.rs"]
#[allow(dead_code)]
mod client;
#[allow(dead_code)]
mod common;

use client::{array, integer, Client, Reply};
use common::Server;

fn bulk(bytes: &[u8]) -> Reply {
    Reply::Bulk(Some(bytes.to_vec()))
}

fn error(message: &str) -> Reply {
    Reply::Error(format!("ERR {message}").into_bytes())
}

// A call that breaks the arity in COMMAND INFO gets the argument-count error.
// A call with a valid count but a bad option gets the syntax error.
#[test]
fn arity_and_syntax_errors_follow_declared_arity() {
    let server = Server::start();
    let mut c = Client::new(&server);

    // Below the declared minimum: XREAD -4, XREADGROUP -7, XTRIM -4.
    assert_eq!(
        c.call(&[b"XREAD", b"k"]),
        error("wrong number of arguments for 'xread' command")
    );
    assert_eq!(
        c.call(&[b"XREAD", b"k", b"1"]),
        error("wrong number of arguments for 'xread' command")
    );
    assert_eq!(
        c.call(&[b"XREAD", b"STREAMS", b"k"]),
        error("wrong number of arguments for 'xread' command")
    );
    assert_eq!(
        c.call(&[b"XREADGROUP", b"GROUP", b"g", b"c", b"STREAMS", b"k"]),
        error("wrong number of arguments for 'xreadgroup' command")
    );
    assert_eq!(
        c.call(&[b"XTRIM", b"k"]),
        error("wrong number of arguments for 'xtrim' command")
    );
    assert_eq!(
        c.call(&[b"XTRIM", b"k", b"1"]),
        error("wrong number of arguments for 'xtrim' command")
    );

    // A count the declared arity allows, with an invalid option: syntax error.
    // SCAN -2, BITCOUNT -2.
    assert_eq!(c.call(&[b"SCAN", b"0", b"BOGUS"]), error("syntax error"));
    assert_eq!(c.call(&[b"SCAN", b"0", b"MATCH"]), error("syntax error"));
    assert_eq!(c.call(&[b"BITCOUNT", b"k", b"0"]), error("syntax error"));
    assert_eq!(
        c.call(&[b"XREAD", b"BOGUS", b"0", b"STREAMS", b"k", b"0"]),
        error("syntax error")
    );
    assert_eq!(
        c.call(&[b"XTRIM", b"k", b"MAXLEN", b"1", b"2", b"3"]),
        error("syntax error")
    );

    // Valid calls keep their replies.
    assert_eq!(c.call(&[b"XADD", b"k", b"1-1", b"f", b"v"]), bulk(b"1-1"));
    assert_eq!(
        c.call(&[b"XREAD", b"STREAMS", b"k", b"0"]),
        array(vec![array(vec![
            bulk(b"k"),
            array(vec![array(vec![
                bulk(b"1-1"),
                array(vec![bulk(b"f"), bulk(b"v")]),
            ])]),
        ])])
    );
    assert_eq!(c.call(&[b"XTRIM", b"k", b"MAXLEN", b"1"]), integer(0));
    assert_eq!(
        c.call(&[b"SCAN", b"0", b"MATCH", b"*"]),
        array(vec![bulk(b"0"), array(vec![bulk(b"k")])])
    );
    assert_eq!(c.call(&[b"BITCOUNT", b"missing"]), integer(0));
    assert_eq!(c.call(&[b"BITCOUNT", b"missing", b"0", b"-1"]), integer(0));
}
